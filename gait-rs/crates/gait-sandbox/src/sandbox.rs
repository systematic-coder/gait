#![allow(dead_code)] // planned feature: kernel write-enforcement sandbox; wired up in a future change

use std::path::PathBuf;

/// Result of applying the sandbox to this process.
#[derive(Debug, Clone)]
pub enum SandboxStatus {
    /// Kernel enforcement active — writes outside `scope.writable` will be rejected at the
    /// syscall level (Landlock on Linux, Seatbelt on macOS).
    Active,
    /// Enforcement is active, but with limits worth reporting (network not
    /// enforced, host filtering absent, rights dropped on a newer ABI).
    ActiveWithNotes { notes: Vec<String> },
    /// Kernel enforcement unavailable on this platform / kernel version. Tier-0 scope gate
    /// in turn.rs still applies; a `SandboxApplied` transcript event is emitted with the reason.
    Unavailable { reason: String },
    /// No scope declared — noop sandbox, no restrictions applied.
    Noop,
}

/// Network access policy for the sandboxed process.
#[derive(Debug, Clone, Default)]
pub enum NetworkPolicy {
    /// No network access (default — most restrictive).
    #[default]
    Deny,
    /// Allow network access to the listed hosts (port 443 typically; TBD).
    Hosts(Vec<String>),
    /// Allow all network access (least restrictive).
    All,
}

/// Exact subpaths and glob patterns denied within an otherwise-granted scope.
/// Applies to reads, metadata/stat, and unlink on macOS, where a denied path is
/// indistinguishable from a missing one. On Linux (Landlock) reads and writes are
/// denied, but `stat` is not controlled and the ancestors of a denied path can
/// only be listed, not otherwise restricted; globs are app-level only. Does not
/// affect execute (see spec Non-goals). A hard floor:
/// nothing in the unlock-grant flow can lift these — the hand always sources this
/// from its own local SandboxConfig, never from the wire (see build_scope_from_impulse).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DenyPolicy {
    /// Exact paths/roots to exclude, including everything beneath them.
    pub subpaths: Vec<PathBuf>,
    /// Glob patterns (e.g. `"**/.env*"`) for cases that don't reduce to a literal path.
    pub globs: Vec<String>,
}

/// Scope of filesystem and network access for the sandboxed process.
#[derive(Debug, Clone, Default)]
pub struct SandboxScope {
    /// Paths the process may read. Empty means "no read restriction" only when `read_all` is set.
    pub readable: Vec<PathBuf>,
    /// Paths the process may write. Writes outside this set are rejected at the syscall level.
    pub writable: Vec<PathBuf>,
    /// `true` when config readable contains `"*"` — disables read restrictions entirely.
    pub read_all: bool,
    pub network: NetworkPolicy,
    /// Whether the process may `bind()` a local loopback port. Independent of
    /// `network` — see `ToolAccess::local_bind` for why binding loopback isn't
    /// folded into the network tier.
    pub local_bind: bool,
    /// Deny policy applied to the read scope — see [`DenyPolicy`] doc comment.
    pub read_deny: DenyPolicy,
    /// Deny policy applied to the write scope — see [`DenyPolicy`] doc comment.
    pub write_deny: DenyPolicy,
    /// Paths that stay writable although a `write_deny` subpath contains them. Set only by the hand from its own layout, never from the wire.
    pub write_allow_in_deny: Vec<PathBuf>,
}

/// Kernel write-enforcement sandbox. Injected at process start (once, before the turn loop).
/// Implemented per-platform; [`NoopSandbox`] is the fallback for tests / Windows.
pub trait Sandbox: Send + Sync {
    /// Apply enforcement before the turn loop. Called once at process start.
    fn apply(&self, scope: &SandboxScope) -> anyhow::Result<SandboxStatus>;
}

// ── NoopSandbox ──────────────────────────────────────────────────────────────

/// No-op sandbox — always returns [`SandboxStatus::Noop`].
/// Used on Windows, in tests, and when no scope is declared.
pub struct NoopSandbox;

impl Sandbox for NoopSandbox {
    fn apply(&self, _scope: &SandboxScope) -> anyhow::Result<SandboxStatus> {
        Ok(SandboxStatus::Noop)
    }
}

// ── LandlockSandbox ──────────────────────────────────────────────────────────

/// Linux Landlock sandbox (kernel 5.13+; ABI 3+ required, else `Unavailable`).
/// Governs reads and writes per the scope (see `landlock_plan`); execute stays
/// unhandled. Confines the calling thread and the children it creates
/// afterwards, so callers must seal before any other thread exists. Sets
/// `no_new_privs`. TCP network rules apply on ABI 4+ (port-only, no host
/// filtering, no UDP); below that the status notes say network is not enforced.
pub struct LandlockSandbox;

impl Sandbox for LandlockSandbox {
    fn apply(&self, scope: &SandboxScope) -> anyhow::Result<SandboxStatus> {
        #[cfg(target_os = "linux")]
        {
            crate::landlock_apply::apply_with_probe(scope, &crate::landlock_apply::probe_abi)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = scope;
            Ok(SandboxStatus::Unavailable {
                reason: "Landlock is Linux-only".into(),
            })
        }
    }
}

// ── SeatbeltSandbox ──────────────────────────────────────────────────────────

/// macOS Seatbelt sandbox — in-process self-seal via sandbox_compile_string/sandbox_apply.
/// Deprecated since macOS Sierra but still used by Chrome/Firefox; revisit if Apple removes it.
pub struct SeatbeltSandbox;

#[cfg(target_os = "macos")]
#[link(name = "sandbox")]
extern "C" {
    fn sandbox_compile_string(
        profile: *const libc::c_char,
        params: *const libc::c_void,
        err: *mut *mut libc::c_char,
    ) -> *mut libc::c_void;
    fn sandbox_apply(profile: *mut libc::c_void) -> libc::c_int;
    fn sandbox_free_profile(profile: *mut libc::c_void);
    fn sandbox_free_error(err: *mut libc::c_char);
}

impl Sandbox for SeatbeltSandbox {
    fn apply(&self, scope: &SandboxScope) -> anyhow::Result<SandboxStatus> {
        #[cfg(target_os = "macos")]
        {
            let profile = sbpl::build_sbpl(scope);
            let c = std::ffi::CString::new(profile)
                .map_err(|e| anyhow::anyhow!("SBPL contained null byte: {e}"))?;
            let mut err: *mut libc::c_char = std::ptr::null_mut();
            let handle = unsafe { sandbox_compile_string(c.as_ptr(), std::ptr::null(), &mut err) };
            if handle.is_null() {
                let reason = if err.is_null() {
                    "sandbox_compile_string returned null (no error string)".to_owned()
                } else {
                    let s = unsafe { std::ffi::CStr::from_ptr(err).to_string_lossy().into_owned() };
                    unsafe { sandbox_free_error(err) };
                    s
                };
                return Ok(SandboxStatus::Unavailable { reason });
            }
            let rc = unsafe { sandbox_apply(handle) };
            unsafe { sandbox_free_profile(handle) };
            if rc == 0 {
                Ok(SandboxStatus::Active)
            } else {
                Ok(SandboxStatus::Unavailable {
                    reason: format!("sandbox_apply returned {rc}"),
                })
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = scope;
            Ok(SandboxStatus::Unavailable {
                reason: "Seatbelt is macOS-only".into(),
            })
        }
    }
}

// ── platform default ─────────────────────────────────────────────────────────

/// Paths that are always readable on this platform regardless of the `readable` config —
/// required for the process to exec, resolve DNS, and do TLS. Returned without the internal
/// `@` literal-vs-subpath sentinel. Exposed so callers (e.g. `gait init`) can surface these
/// in generated config comments so users know what the sandbox implicitly allows.
pub fn platform_system_reads() -> &'static [&'static str] {
    #[cfg(target_os = "macos")]
    {
        &[
            "/", "/usr", "/System", "/Library", "/bin", "/sbin", "/private", "/var", "/etc", "/dev",
        ]
    }
    #[cfg(target_os = "linux")]
    {
        &[
            "/usr", "/lib", "/lib64", "/bin", "/sbin", "/etc", "/proc", "/dev",
        ]
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        &[]
    }
}

/// Return the appropriate sandbox for this platform.
pub fn platform_sandbox() -> Box<dyn Sandbox> {
    if cfg!(target_os = "linux") {
        Box::new(LandlockSandbox)
    } else if cfg!(target_os = "macos") {
        Box::new(SeatbeltSandbox)
    } else {
        Box::new(NoopSandbox)
    }
}

// ── brain_scope ───────────────────────────────────────────────────────────────

/// Build the brain's self-seal scope: compute + network only; all disk data arrives
/// via `BrainInit` / spine relay.
///
/// The brain is a pure compute process — it holds no codebase paths, reads no files,
/// and writes nothing to disk. All context (session log, file previews, permissions)
/// is delivered in-memory by the spine before the seal is applied. Outbound network
/// is required for LLM API calls (api.anthropic.com:443 via reqwest+rustls).
///
/// Validated spike (macOS 15 / Darwin 24.5.0): platform-default read paths
/// (dyld, /usr, /System, /Library, /private, /bin, /sbin, /var, /etc, /dev)
/// are sufficient for process exec + DNS + TLS with bundled webpki-roots.
/// No codebase or gait-dir reads are needed after `BrainInit` is delivered.
pub fn brain_scope() -> SandboxScope {
    SandboxScope {
        read_all: false,
        readable: vec![],
        writable: vec![],
        network: NetworkPolicy::All,
        // The sealed brain itself never binds a local port — only tool/hand
        // processes it dispatches (e.g. a shell running `flutter test`) do.
        local_bind: false,
        read_deny: DenyPolicy::default(),
        write_deny: DenyPolicy::default(),
        write_allow_in_deny: Vec::new(),
    }
}

/// Resolve `.` and `..` components lexically, without touching the filesystem.
/// Unlike `canonicalize`, this does NOT resolve symlinks (so it is a sound,
/// disk-free approximation for the sealed brain's advisory scope pre-check;
/// the hand's kernel seal remains the authoritative enforcement).
pub fn normalize_lexical(path: &std::path::Path) -> std::path::PathBuf {
    debug_assert!(
        path.is_absolute(),
        "normalize_lexical: caller must pass an absolute path"
    );
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Join `target` onto `base` and return the lexically normalized result. An
/// absolute `target` replaces `base` entirely (as `Path::join` does), so
/// callers get one shared, cleaned path for both relative and absolute
/// delegated targets.
pub fn clean_target(base: &std::path::Path, target: &std::path::Path) -> std::path::PathBuf {
    normalize_lexical(&base.join(target))
}

/// Where `path` really lands: every symlink on the way is followed, including a
/// dangling one. Components that exist come back with their on-disk case (which
/// may differ from the requested case on case-insensitive filesystems such as
/// macOS's default APFS); not-yet-existing components stay as written. `None`
/// when that cannot be determined (relative path, link loop, unreadable
/// component) — callers must treat `None` as out of scope.
pub fn resolve_links(path: &std::path::Path) -> Option<std::path::PathBuf> {
    use std::path::Component;
    if !path.is_absolute() {
        return None;
    }
    let mut resolved = std::path::PathBuf::from("/");
    let mut queue: Vec<std::ffi::OsString> = path
        .components()
        .filter_map(|c| match c {
            Component::RootDir | Component::Prefix(_) | Component::CurDir => None,
            other => Some(other.as_os_str().to_os_string()),
        })
        .collect();
    queue.reverse();
    let mut hops = 0u32;
    while let Some(name) = queue.pop() {
        match name.to_str() {
            Some("..") => {
                resolved.pop();
            }
            Some(".") => {}
            _ => {
                let next = resolved.join(&name);
                match std::fs::symlink_metadata(&next) {
                    Ok(md) if md.file_type().is_symlink() => {
                        hops += 1;
                        if hops > 40 {
                            return None;
                        }
                        let target = std::fs::read_link(&next).ok()?;
                        if target.is_absolute() {
                            resolved = std::path::PathBuf::from("/");
                        }
                        // `queue` is a stack: pop() takes the next component to
                        // walk. The components still queued belong AFTER the
                        // link target, so they stay in place; the target's
                        // components are pushed on top of them in reverse
                        // order, so the target's first component is popped
                        // first.
                        for comp in target.components().rev() {
                            match comp {
                                Component::RootDir | Component::Prefix(_) | Component::CurDir => {}
                                other => queue.push(other.as_os_str().to_os_string()),
                            }
                        }
                    }
                    Ok(_) => resolved = next,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => resolved = next,
                    Err(_) => return None,
                }
            }
        }
    }
    repair_on_disk_case(resolved)
}

/// Replace the longest ancestor of `resolved` that exists (including
/// `resolved` itself) with its `std::fs::canonicalize` form — which reports
/// the true on-disk names — and append the remaining non-existing components
/// unchanged. On case-insensitive filesystems (macOS) opening `Secrets/X` may
/// actually open `secrets/x`; this makes the returned path match the disk
/// without lowercasing anything. `None` when canonicalize of an existing
/// ancestor fails.
fn repair_on_disk_case(resolved: std::path::PathBuf) -> Option<std::path::PathBuf> {
    let mut ancestor = resolved.clone();
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if std::fs::symlink_metadata(&ancestor).is_ok() {
            let canonical = std::fs::canonicalize(&ancestor).ok()?;
            let mut out = canonical;
            for comp in missing.iter().rev() {
                out.push(comp);
            }
            return Some(out);
        }
        let popped = ancestor
            .components()
            .next_back()
            .map(|c| c.as_os_str().to_os_string())?;
        ancestor.pop();
        missing.push(popped);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    // ── normalize_lexical tests ───────────────────────────────────────────────

    #[test]
    fn normalize_lexical_resolves_dotdot() {
        // Use an absolute path — normalize_lexical requires absolute paths (debug_assert).
        let result = normalize_lexical(std::path::Path::new("/a/b/../c"));
        assert_eq!(result, PathBuf::from("/a/c"));
    }

    #[test]
    fn normalize_lexical_removes_single_dot() {
        let result = normalize_lexical(std::path::Path::new("/x/./y"));
        assert_eq!(result, PathBuf::from("/x/y"));
    }

    #[test]
    fn normalize_lexical_absolute_with_dotdot() {
        let result = normalize_lexical(std::path::Path::new("/a/b/../c"));
        assert_eq!(result, PathBuf::from("/a/c"));
    }

    #[test]
    fn normalize_lexical_no_change_needed() {
        let result = normalize_lexical(std::path::Path::new("/a/b/c"));
        assert_eq!(result, PathBuf::from("/a/b/c"));
    }

    #[test]
    fn clean_target_handles_absolute_and_relative() {
        let base = std::path::Path::new("/ws/codebase");
        // An absolute target replaces base; `..` is resolved lexically.
        let abs = clean_target(base, std::path::Path::new("/ws/codebase/src/../lib.rs"));
        assert_eq!(abs, PathBuf::from("/ws/codebase/lib.rs"));
        // A relative target is joined onto base, then cleaned.
        let rel = clean_target(base, std::path::Path::new("src/../main.rs"));
        assert_eq!(rel, PathBuf::from("/ws/codebase/main.rs"));
    }

    // ── resolve_links tests ──────────────────────────────────────────────────

    #[cfg(unix)]
    fn canonical(dir: &std::path::Path) -> std::path::PathBuf {
        dir.canonicalize().unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn resolve_links_follows_a_directory_link() {
        let tmp = tempfile::TempDir::new().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(real.join("deep")).unwrap();
        std::os::unix::fs::symlink(&real, tmp.path().join("link")).unwrap();

        let resolved = resolve_links(&tmp.path().join("link/deep")).unwrap();
        assert_eq!(
            resolved,
            canonical(&real).join("deep"),
            "directory link must be followed: {resolved:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_links_follows_a_dangling_link() {
        let tmp = tempfile::TempDir::new().unwrap();
        let missing = tmp.path().join("missing");
        std::os::unix::fs::symlink(&missing, tmp.path().join("dangling")).unwrap();

        // The link target does not exist, but it must still be resolved as written.
        let resolved = resolve_links(&tmp.path().join("dangling")).unwrap();
        assert_eq!(resolved, canonical(tmp.path()).join("missing"));

        // A file under the dangling link lands on the kept-as-written leaf.
        let resolved = resolve_links(&tmp.path().join("dangling/f.txt")).unwrap();
        assert_eq!(resolved, canonical(tmp.path()).join("missing/f.txt"));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_links_keeps_missing_components() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("exists")).unwrap();

        let resolved = resolve_links(&tmp.path().join("exists/no/such/file.rs")).unwrap();
        assert_eq!(
            resolved,
            canonical(tmp.path()).join("exists/no/such/file.rs"),
            "components that do not exist yet are kept as written: {resolved:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_links_follows_a_relative_link_with_dotdot() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = canonical(tmp.path());
        std::fs::create_dir_all(tmp.path().join("a/b")).unwrap();
        std::fs::create_dir_all(tmp.path().join("c")).unwrap();
        std::fs::write(tmp.path().join("c/real.txt"), "x").unwrap();
        // From a/b, ../../c reaches tmp/c.
        std::os::unix::fs::symlink("../../c/real.txt", tmp.path().join("a/b/rel")).unwrap();

        let resolved = resolve_links(&tmp.path().join("a/b/rel")).unwrap();
        assert_eq!(resolved, base.join("c/real.txt"));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_links_keeps_order_after_a_link() {
        let tmp = tempfile::TempDir::new().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(real.join("a/b")).unwrap();
        std::fs::write(real.join("a/b/f.txt"), "x").unwrap();
        // Absolute target.
        std::os::unix::fs::symlink(&real, tmp.path().join("link")).unwrap();
        // Relative multi-component target.
        std::os::unix::fs::symlink("real/a", tmp.path().join("rel")).unwrap();

        let expected = canonical(&real).join("a/b/f.txt");
        let resolved = resolve_links(&tmp.path().join("link/a/b/f.txt")).unwrap();
        assert_eq!(
            resolved, expected,
            "components after an absolute link must keep their order: {resolved:?}"
        );
        let resolved = resolve_links(&tmp.path().join("rel/b/f.txt")).unwrap();
        assert_eq!(
            resolved, expected,
            "components after a relative multi-component link must keep their order: {resolved:?}"
        );
    }

    /// Probe whether the temp filesystem is case-insensitive; case-sensitivity
    /// tests return early when it is not (nothing to test there).
    #[cfg(unix)]
    fn fs_is_case_insensitive(dir: &std::path::Path) -> bool {
        let probe = dir.join("probe");
        std::fs::write(&probe, b"").unwrap();
        dir.join("PROBE").exists()
    }

    #[cfg(unix)]
    #[test]
    fn resolve_links_returns_the_on_disk_case() {
        let tmp = tempfile::TempDir::new().unwrap();
        if !fs_is_case_insensitive(tmp.path()) {
            return;
        }
        let secrets = tmp.path().join("secrets");
        std::fs::create_dir_all(&secrets).unwrap();
        std::fs::write(secrets.join("x"), "s").unwrap();

        // An existing path opened with the wrong case resolves to its on-disk form.
        let resolved = resolve_links(&tmp.path().join("SECRETS/X")).unwrap();
        assert_eq!(resolved, canonical(tmp.path()).join("secrets/x"));

        // Not-yet-existing components stay as written (under the on-disk
        // case of the existing ancestor).
        let resolved = resolve_links(&tmp.path().join("Secrets/new-file")).unwrap();
        assert_eq!(resolved, canonical(tmp.path()).join("secrets/new-file"));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_links_gives_none_for_a_loop_and_for_relative_paths() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::os::unix::fs::symlink("loop", tmp.path().join("loop")).unwrap();
        assert!(
            resolve_links(&tmp.path().join("loop")).is_none(),
            "a self-link loop must resolve to None"
        );

        assert!(
            resolve_links(std::path::Path::new("relative/path")).is_none(),
            "a relative path must resolve to None"
        );
    }

    #[test]
    fn noop_returns_noop() {
        let scope = SandboxScope {
            writable: vec![PathBuf::from("src/")],
            ..Default::default()
        };
        let s = NoopSandbox.apply(&scope).unwrap();
        assert!(matches!(s, SandboxStatus::Noop));
    }

    // Seatbelt.apply() irreversibly seals the calling process on macOS; calling
    // it in a unit test poisons all subsequent tests in the same binary. The
    // enforcement is exercised by the ignored integration test in
    // tests/seatbelt_seal.rs. Only run the in-process call on non-macOS
    // where an unavailable Landlock kernel returns Unavailable without side effects.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn seatbelt_returns_unavailable_on_non_macos() {
        let scope = SandboxScope {
            writable: vec![PathBuf::from("src/")],
            ..Default::default()
        };
        let s = SeatbeltSandbox.apply(&scope).unwrap();
        assert!(matches!(s, SandboxStatus::Unavailable { .. }));
    }

    #[test]
    fn platform_sandbox_is_box_dyn_sandbox() {
        // Just verifies the constructor compiles and returns the right trait object.
        // Calling .apply() here on macOS would irreversibly seal the test process;
        // enforcement is tested in tests/seatbelt_seal.rs (ignored by default).
        let _sb: Box<dyn Sandbox> = platform_sandbox();
    }

    #[test]
    fn noop_sandbox_with_default_scope_returns_noop() {
        let s = NoopSandbox.apply(&SandboxScope::default()).unwrap();
        assert!(matches!(s, SandboxStatus::Noop));
    }

    #[test]
    fn sbpl_denies_by_default_and_allows_writable_subpaths() {
        let scope = SandboxScope {
            writable: vec![PathBuf::from("/repo"), PathBuf::from("/tmp/gait-hand-abc")],
            readable: vec![],
            read_all: true,
            network: NetworkPolicy::Deny,
            local_bind: false,
            read_deny: DenyPolicy::default(),
            write_deny: DenyPolicy::default(),
            write_allow_in_deny: Vec::new(),
        };
        let p = build_sbpl(&scope);
        assert!(p.contains("(deny default)"));
        assert!(
            p.contains("(allow file-read*)"),
            "read_all=true must emit blanket read"
        );
        assert!(
            p.contains("(subpath \"/repo\")"),
            "writable root must appear"
        );
        assert!(p.contains("(subpath \"/tmp/gait-hand-abc\")"));
        assert!(
            !p.contains("network-outbound"),
            "deny network must not emit network rules"
        );
    }

    #[test]
    fn sbpl_allows_network_with_dns_stanza() {
        let scope = SandboxScope {
            writable: vec![PathBuf::from("/repo")],
            readable: vec![],
            read_all: true,
            network: NetworkPolicy::All,
            local_bind: false,
            read_deny: DenyPolicy::default(),
            write_deny: DenyPolicy::default(),
            write_allow_in_deny: Vec::new(),
        };
        let p = build_sbpl(&scope);
        assert!(p.contains("(allow network-outbound)"));
        assert!(
            p.contains("(allow system-socket)"),
            "DNS requires system-socket"
        );
        assert!(
            p.contains("mDNSResponder"),
            "DNS requires mach-lookup mDNSResponder"
        );
    }

    #[test]
    fn sbpl_hosts_allowlist_emits_network_rules() {
        // Hosts allowlist: kernel-level = allow-all egress (app-level host check is separate)
        let scope = SandboxScope {
            writable: vec![],
            readable: vec![],
            read_all: true,
            network: NetworkPolicy::Hosts(vec!["github.com".to_owned()]),
            local_bind: false,
            read_deny: DenyPolicy::default(),
            write_deny: DenyPolicy::default(),
            write_allow_in_deny: Vec::new(),
        };
        let p = build_sbpl(&scope);
        assert!(
            p.contains("(allow network-outbound)"),
            "Hosts mode must allow outbound"
        );
        assert!(p.contains("(allow system-socket)"));
        assert!(
            p.contains("mDNSResponder"),
            "Hosts mode must emit DNS stanza for mDNSResponder"
        );
    }

    #[test]
    fn sbpl_network_all_allows_trustd() {
        let scope = SandboxScope {
            readable: vec![],
            writable: vec![],
            read_all: false,
            network: NetworkPolicy::All,
            local_bind: false,
            read_deny: DenyPolicy::default(),
            write_deny: DenyPolicy::default(),
            write_allow_in_deny: Vec::new(),
        };
        let sbpl = build_sbpl(&scope);
        assert!(
            sbpl.contains(r#"(allow mach-lookup (global-name "com.apple.trustd"))"#),
            "expected trustd mach-lookup grant in SBPL output, got:\n{sbpl}"
        );
    }

    #[test]
    fn sbpl_network_hosts_allows_trustd() {
        let scope = SandboxScope {
            readable: vec![],
            writable: vec![],
            read_all: false,
            network: NetworkPolicy::Hosts(vec!["github.com".into()]),
            local_bind: false,
            read_deny: DenyPolicy::default(),
            write_deny: DenyPolicy::default(),
            write_allow_in_deny: Vec::new(),
        };
        let sbpl = build_sbpl(&scope);
        assert!(
            sbpl.contains(r#"(allow mach-lookup (global-name "com.apple.trustd"))"#),
            "expected trustd mach-lookup grant in SBPL output, got:\n{sbpl}"
        );
    }

    #[test]
    fn sbpl_local_bind_emits_network_bind_scoped_to_loopback() {
        // Regression: a shell command that binds a local loopback port (e.g.
        // Flutter's test-runner VM-service/HTTP server) needs `network-bind`,
        // which is a distinct Seatbelt operation from `network-inbound`/
        // `network-outbound` — granting those alone still EPERMs on bind().
        let scope = SandboxScope {
            readable: vec![],
            writable: vec![],
            read_all: false,
            network: NetworkPolicy::Deny,
            local_bind: true,
            read_deny: DenyPolicy::default(),
            write_deny: DenyPolicy::default(),
            write_allow_in_deny: Vec::new(),
        };
        let p = build_sbpl(&scope);
        assert!(
            p.contains(r#"(allow network-bind (local ip "localhost:*"))"#),
            "local_bind=true must emit a network-bind rule scoped to loopback: {p}"
        );
    }

    #[test]
    fn sbpl_local_bind_false_emits_no_network_bind_rule() {
        let scope = SandboxScope {
            readable: vec![],
            writable: vec![],
            read_all: false,
            network: NetworkPolicy::All,
            local_bind: false,
            read_deny: DenyPolicy::default(),
            write_deny: DenyPolicy::default(),
            write_allow_in_deny: Vec::new(),
        };
        let p = build_sbpl(&scope);
        assert!(
            !p.contains("network-bind"),
            "local_bind=false must not emit network-bind even under full network policy: {p}"
        );
    }

    #[test]
    fn deny_subpaths_are_emitted_after_the_allows() {
        let scope = SandboxScope {
            read_all: true,
            readable: vec![],
            writable: vec![PathBuf::from("/repo")],
            network: NetworkPolicy::Deny,
            local_bind: false,
            read_deny: DenyPolicy {
                subpaths: vec![PathBuf::from("/secret/id")],
                globs: vec![],
            },
            write_deny: DenyPolicy {
                subpaths: vec![PathBuf::from("/repo/.git")],
                globs: vec![],
            },
            write_allow_in_deny: Vec::new(),
        };
        let p = build_sbpl(&scope);
        let allow = p.find("(allow file-read*)").unwrap();
        let deny = p
            .find("(deny file-read* file-write* (subpath \"/secret/id\"))")
            .unwrap();
        assert!(deny > allow, "{p}");
        assert!(
            p.contains("(deny file-write* (subpath \"/repo/.git\"))"),
            "{p}"
        );
    }

    #[test]
    fn the_profile_emits_an_allow_inside_a_deny_after_the_deny() {
        let scope = SandboxScope {
            writable: vec![PathBuf::from("/repo")],
            write_deny: DenyPolicy {
                subpaths: vec![PathBuf::from("/repo/gait")],
                globs: vec![],
            },
            write_allow_in_deny: vec![PathBuf::from("/repo/gait/outputs")],
            ..Default::default()
        };
        let p = build_sbpl(&scope);
        let deny = p
            .find("(deny file-write* (subpath \"/repo/gait\"))")
            .unwrap();
        let allow = p
            .find("(allow file-write* file-read* (subpath \"/repo/gait/outputs\"))")
            .unwrap();
        assert!(allow > deny, "{p}");
    }

    /// A real kernel seal: a process under the generated profile cannot read a
    /// denied folder even though it holds a blanket read allow.
    #[cfg(target_os = "macos")]
    #[test]
    fn sealed_process_cannot_read_a_denied_folder() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("identity");
        std::fs::create_dir_all(&secret).unwrap();
        std::fs::write(secret.join("device.jwk.json"), b"private").unwrap();
        let open = dir.path().join("open.txt");
        std::fs::write(&open, b"fine").unwrap();
        let scope = SandboxScope {
            read_all: true,
            readable: vec![],
            writable: vec![],
            network: NetworkPolicy::Deny,
            local_bind: false,
            read_deny: DenyPolicy {
                subpaths: vec![secret.clone()],
                globs: vec![],
            },
            write_deny: DenyPolicy::default(),
            write_allow_in_deny: Vec::new(),
        };
        let profile = build_sbpl(&scope);
        let run = |file: &std::path::Path| {
            std::process::Command::new("/usr/bin/sandbox-exec")
                .args(["-p", &profile, "/bin/cat"])
                .arg(file)
                .output()
                .unwrap()
        };
        let allowed = run(&open);
        assert!(
            allowed.status.success(),
            "control read failed: {}",
            String::from_utf8_lossy(&allowed.stderr)
        );
        assert_eq!(allowed.stdout, b"fine");
        let denied = run(&secret.join("device.jwk.json"));
        assert!(!denied.status.success(), "the denied folder was readable");
        assert!(denied.stdout.is_empty());
    }

    // The SBPL defaults asserted here are the macOS system paths.
    #[cfg(target_os = "macos")]
    #[test]
    fn confined_reads_include_platform_defaults_and_scope() {
        let scope = SandboxScope {
            read_all: false,
            readable: vec![PathBuf::from("/repo")],
            writable: vec![PathBuf::from("/repo")],
            network: NetworkPolicy::Deny,
            local_bind: false,
            read_deny: DenyPolicy::default(),
            write_deny: DenyPolicy::default(),
            write_allow_in_deny: Vec::new(),
        };
        let p = build_sbpl(&scope);
        assert!(
            !p.contains("(allow file-read*)"),
            "must NOT blanket-allow reads"
        );
        // Platform defaults: broad paths validated on Darwin 24.5.0.
        assert!(p.contains("(subpath \"/usr\")"), "must allow /usr: {p}");
        assert!(
            p.contains("(subpath \"/System\")"),
            "must allow /System: {p}"
        );
        assert!(
            p.contains("(subpath \"/private\")"),
            "must allow /private: {p}"
        );
        assert!(
            p.contains("(literal \"/\")"),
            "must allow root literal: {p}"
        );
        assert!(p.contains("(subpath \"/repo\")")); // scope readable
    }

    #[test]
    fn sbpl_escapes_quotes_and_backslashes_in_paths() {
        // Paths with " or \ are legal on macOS and must not break the SBPL profile.
        let scope = SandboxScope {
            writable: vec![PathBuf::from("/repo/a\"b"), PathBuf::from("/repo/c\\d")],
            readable: vec![],
            read_all: true,
            network: NetworkPolicy::Deny,
            local_bind: false,
            read_deny: DenyPolicy::default(),
            write_deny: DenyPolicy::default(),
            write_allow_in_deny: Vec::new(),
        };
        let p = build_sbpl(&scope);
        assert!(
            p.contains(r#"(subpath "/repo/a\"b")"#),
            "double-quote in path must be escaped: {p}"
        );
        assert!(
            p.contains(r#"(subpath "/repo/c\\d")"#),
            "backslash in path must be escaped: {p}"
        );
    }

    #[test]
    fn sbpl_regex_for_a_name_glob_is_anchored_and_covers_the_subtree() {
        use super::ceiling::compile_deny_glob;
        use super::sbpl::{escape_ere_str, glob_to_sbpl_regex};

        let g = compile_deny_glob("**/.env").unwrap();
        assert_eq!(
            glob_to_sbpl_regex(&g).as_deref(),
            Some(r#"^.*/\.env(/.*)?$"#)
        );
        let g = compile_deny_glob("**/*.jwk").unwrap();
        assert_eq!(
            glob_to_sbpl_regex(&g).as_deref(),
            Some(r#"^.*/[^/]*\.jwk(/.*)?$"#)
        );

        // An anchored shape: the non-glob prefix, canonicalised exactly as the
        // subpath rules are, plus the segment globs.
        let g = compile_deny_glob("/h/.gait-*/auth.json").unwrap();
        let canon = std::fs::canonicalize("/h").unwrap_or_else(|_| "/h".into());
        let expected = format!(
            r#"^{}/\.gait-[^/]*/auth\.json(/.*)?$"#,
            escape_ere_str(&canon.to_string_lossy())
        );
        assert_eq!(glob_to_sbpl_regex(&g), Some(expected));

        // A leading-`*` shape has no literal path to anchor on: it no longer
        // compiles (reported by `unsupported_deny_globs`), so no rule is
        // emitted at all (a rule anchored at nothing would deny too much).
        assert!(compile_deny_glob("*/.env").is_none());
    }

    #[test]
    fn sbpl_regex_escapes_metacharacters_and_sbpl_string_characters() {
        use super::ceiling::compile_deny_glob;
        use super::sbpl::{glob_to_sbpl_regex, sbpl_escape_str};

        // ERE metacharacters in a literal segment are escaped, so the path is
        // matched literally: `.` and `+` here.
        let g = compile_deny_glob("/opt/a.b+c/.env").unwrap();
        assert_eq!(
            glob_to_sbpl_regex(&g).as_deref(),
            Some(r#"^/opt/a\.b\+c/\.env(/.*)?$"#)
        );

        // Both escaping layers on one path holding every awkward character
        // (`.`, `+`, a quote, a backslash): the ERE layer escapes the regex
        // metacharacters and leaves `"` alone, then the SBPL string layer
        // escapes the backslash and the quote for the `#"..."` literal.
        let pattern = r#"/opt/a.b+c/q"d\e/.env"#;
        let g = compile_deny_glob(pattern).unwrap();
        let re = glob_to_sbpl_regex(&g).unwrap();
        assert_eq!(re, r#"^/opt/a\.b\+c/q"d\\e/\.env(/.*)?$"#);
        assert_eq!(
            sbpl_escape_str(&re),
            r#"^/opt/a\\.b\\+c/q\"d\\\\e/\\.env(/.*)?$"#
        );

        // The rule as `build_sbpl` writes it, with both layers applied.
        let scope = SandboxScope {
            read_all: true,
            readable: vec![],
            writable: vec![],
            network: NetworkPolicy::Deny,
            local_bind: false,
            read_deny: DenyPolicy {
                subpaths: vec![],
                globs: vec![pattern.to_string()],
            },
            write_deny: DenyPolicy::default(),
            write_allow_in_deny: Vec::new(),
        };
        let p = build_sbpl(&scope);
        assert!(
            p.contains(
                r#"(deny file-read* file-write* (regex #"^/opt/a\\.b\\+c/q\"d\\\\e/\\.env(/.*)?$"))"#
            ),
            "{p}"
        );
    }

    #[test]
    fn sbpl_emits_glob_regex_denies_after_the_allows_and_subpath_denies() {
        let scope = SandboxScope {
            read_all: true,
            readable: vec![],
            writable: vec![PathBuf::from("/repo")],
            network: NetworkPolicy::Deny,
            local_bind: false,
            read_deny: DenyPolicy {
                subpaths: vec![PathBuf::from("/repo/secret")],
                globs: vec!["**/.env".to_string()],
            },
            write_deny: DenyPolicy {
                subpaths: vec![],
                globs: vec!["**/*.key".to_string()],
            },
            write_allow_in_deny: Vec::new(),
        };
        let p = build_sbpl(&scope);
        let read_rule = p
            .find(r#"(deny file-read* file-write* (regex #"^.*/\\.env(/.*)?$"))"#)
            .unwrap_or_else(|| panic!("read glob rule missing: {p}"));
        let write_rule = p
            .find(r#"(deny file-write* (regex #"^.*/[^/]*\\.key(/.*)?$"))"#)
            .unwrap_or_else(|| panic!("write glob rule missing: {p}"));
        let allow = p.find("(allow file-read*)").unwrap();
        let subpath_deny = p.find("(deny file-read* file-write* (subpath").unwrap();
        assert!(read_rule > allow, "{p}");
        assert!(read_rule > subpath_deny, "{p}");
        assert!(write_rule > read_rule, "{p}");

        // A glob that does not compile emits nothing.
        let scope = SandboxScope {
            read_deny: DenyPolicy {
                subpaths: vec![],
                globs: vec!["/a/**/b".to_string()],
            },
            write_deny: DenyPolicy::default(),
            write_allow_in_deny: Vec::new(),
            ..scope
        };
        let p = build_sbpl(&scope);
        assert!(!p.contains("(regex #\""), "{p}");
    }

    /// Regression guard: `brain_scope()` must emit a confined-read SBPL profile —
    /// no blanket `(allow file-read*)`, platform-default reads only, full network.
    ///
    /// If this test fails after a `brain_scope()` change, re-run the runtime audit
    /// (Steps 1 and 4 in task-2-brief.md) before relaxing `read_all`.
    #[test]
    fn brain_scope_emits_confined_read_profile() {
        let scope = brain_scope();
        assert!(!scope.read_all, "brain_scope must NOT set read_all=true");
        assert!(
            scope.readable.is_empty(),
            "brain_scope must have empty readable"
        );
        assert!(
            scope.writable.is_empty(),
            "brain_scope must have empty writable"
        );
        assert!(
            matches!(scope.network, NetworkPolicy::All),
            "brain_scope must allow all network"
        );

        let p = build_sbpl(&scope);
        assert!(
            !p.contains("(allow file-read*)"),
            "brain_scope profile must NOT blanket-allow file reads: {p}"
        );
        assert!(
            p.contains("(allow network-outbound)"),
            "brain_scope profile must allow network outbound: {p}"
        );
        assert!(
            p.contains("(allow system-socket)"),
            "brain_scope profile must allow system-socket for DNS: {p}"
        );
        // Platform defaults must still be present so dyld/TLS can run.
        #[cfg(target_os = "macos")]
        {
            assert!(p.contains("(subpath \"/usr\")"), "must allow /usr: {p}");
            assert!(
                p.contains("(subpath \"/System\")"),
                "must allow /System: {p}"
            );
            assert!(
                p.contains("(literal \"/\")"),
                "must allow root literal: {p}"
            );
        }
    }

    #[test]
    fn bound_request_ignores_brain_claimed_scope() {
        use gait_types::config::SandboxConfig;
        use std::path::Path;
        // A read tool with a bogus claimed writable must get empty writable.
        let cfg = SandboxConfig::default();
        let scope =
            super::ceiling::bound_request("read", &cfg, Path::new("/repo"), Path::new("/tmp/jail"))
                .unwrap();
        assert!(scope.writable.is_empty(), "read tool must not get writable");
        assert!(!scope.read_all, "default config must confine reads");
    }

    #[test]
    fn bound_request_shell_gets_writes_and_spawns() {
        use gait_types::config::SandboxConfig;
        use std::path::{Path, PathBuf};
        let cfg = SandboxConfig::default();
        let scope = super::ceiling::bound_request(
            "shell",
            &cfg,
            Path::new("/repo"),
            Path::new("/tmp/jail"),
        )
        .unwrap();
        assert!(scope.writable.contains(&PathBuf::from("/repo")));
        assert!(scope.writable.contains(&PathBuf::from("/tmp/jail")));
    }

    #[test]
    fn bound_request_unknown_tool_gets_no_access() {
        use gait_types::config::SandboxConfig;
        use std::path::Path;
        let cfg = SandboxConfig::default();
        let scope = super::ceiling::bound_request(
            "spawn_agent",
            &cfg,
            Path::new("/repo"),
            Path::new("/tmp/jail"),
        )
        .unwrap();
        assert!(scope.writable.is_empty());
        assert!(scope.readable.is_empty());
        assert!(matches!(scope.network, NetworkPolicy::Deny));
    }

    #[test]
    fn read_only_tool_gets_no_writable() {
        use gait_types::config::SandboxConfig;
        use gait_types::types::ToolAccess;
        use std::path::Path;
        let cfg = SandboxConfig::default();
        let scope = super::ceiling::compute_scope(
            ToolAccess {
                reads: true,
                ..Default::default()
            },
            &cfg,
            Path::new("/repo"),
            Path::new("/tmp/jail"),
        )
        .unwrap();
        assert!(
            scope.writable.is_empty(),
            "read-only tool must not be granted writes"
        );
        assert!(scope.readable.iter().any(|p| p == Path::new("/repo")));
    }

    #[test]
    fn write_tool_gets_codebase_and_jail_writable() {
        use gait_types::config::SandboxConfig;
        use gait_types::types::ToolAccess;
        use std::path::{Path, PathBuf};
        let cfg = SandboxConfig::default();
        let scope = super::ceiling::compute_scope(
            ToolAccess {
                reads: true,
                writes: true,
                ..Default::default()
            },
            &cfg,
            Path::new("/repo"),
            Path::new("/tmp/jail"),
        )
        .unwrap();
        assert!(scope.writable.contains(&PathBuf::from("/repo")));
        assert!(scope.writable.contains(&PathBuf::from("/tmp/jail")));
    }

    #[test]
    fn network_tool_denied_when_config_off() {
        use gait_types::config::SandboxConfig;
        use gait_types::types::ToolAccess;
        use std::path::Path;
        let cfg = SandboxConfig::default(); // network: Off
        let scope = super::ceiling::compute_scope(
            ToolAccess {
                network: true,
                ..Default::default()
            },
            &cfg,
            Path::new("/repo"),
            Path::new("/tmp/jail"),
        )
        .unwrap();
        assert!(matches!(scope.network, NetworkPolicy::Deny));
    }

    #[test]
    fn strict_config_confines_reads_by_default() {
        use gait_types::config::SandboxConfig;
        use gait_types::types::ToolAccess;
        use std::path::{Path, PathBuf};
        let cfg = SandboxConfig::default(); // readable: []
        let scope = super::ceiling::compute_scope(
            ToolAccess {
                reads: true,
                ..Default::default()
            },
            &cfg,
            Path::new("/repo"),
            Path::new("/tmp/jail"),
        )
        .unwrap();
        assert!(!scope.read_all, "default must confine reads");
        assert!(scope.readable.contains(&PathBuf::from("/repo")));
    }

    #[test]
    fn star_readable_opens_reads() {
        use gait_types::config::SandboxConfig;
        use gait_types::types::ToolAccess;
        use std::path::Path;
        let cfg = SandboxConfig {
            readable: vec!["*".into()],
            ..Default::default()
        };
        let scope = super::ceiling::compute_scope(
            ToolAccess {
                reads: true,
                ..Default::default()
            },
            &cfg,
            Path::new("/repo"),
            Path::new("/tmp/jail"),
        )
        .unwrap();
        assert!(scope.read_all);
    }

    #[test]
    fn access_for_tool_shell_network_default_false() {
        use gait_types::config::SandboxConfig;
        let cfg = SandboxConfig::default();
        let access = super::ceiling::access_for_tool("shell", &cfg);
        assert!(!access.network);
    }

    #[test]
    fn access_for_tool_shell_network_overridden_true() {
        use gait_types::config::{SandboxConfig, ToolAccessOverride};
        let mut cfg = SandboxConfig::default();
        cfg.tools.insert(
            "shell".to_string(),
            ToolAccessOverride {
                reads: None,
                writes: None,
                network: Some(true),
                local_bind: None,
            },
        );
        let access = super::ceiling::access_for_tool("shell", &cfg);
        assert!(access.network);
        // reads/writes keep their built-in default (true for shell) since the
        // override left them unset.
        assert!(access.reads);
        assert!(access.writes);
    }

    #[test]
    fn access_for_tool_unset_override_fields_fall_through_to_default() {
        use gait_types::config::{SandboxConfig, ToolAccessOverride};
        let mut cfg = SandboxConfig::default();
        cfg.tools.insert(
            "webfetch".to_string(),
            ToolAccessOverride {
                reads: Some(true),
                writes: None,
                network: None,
                local_bind: None,
            },
        );
        let access = super::ceiling::access_for_tool("webfetch", &cfg);
        assert!(access.reads); // overridden
        assert!(access.network); // built-in default for webfetch, unset in override
    }

    #[test]
    fn bound_request_applies_per_tool_override() {
        use gait_types::config::{NetworkConfig, SandboxConfig, ToolAccessOverride};
        use std::path::Path;
        let mut cfg = SandboxConfig {
            network: NetworkConfig::All,
            ..Default::default()
        };
        cfg.tools.insert(
            "shell".to_string(),
            ToolAccessOverride {
                reads: None,
                writes: None,
                network: Some(true),
                local_bind: None,
            },
        );
        let scope =
            super::ceiling::bound_request("shell", &cfg, Path::new("/tmp"), Path::new("/tmp"))
                .unwrap();
        // NetworkPolicy does not derive PartialEq (confirmed: sandbox.rs's existing
        // tests all use matches!, not assert_eq!, for this exact reason) — use
        // matches! here too, not assert_eq!.
        assert!(matches!(scope.network, NetworkPolicy::All));
    }

    #[test]
    fn codebase_var_expands_in_readable_and_writable() {
        use gait_types::config::SandboxConfig;
        use gait_types::types::ToolAccess;
        use std::path::{Path, PathBuf};
        let cfg = SandboxConfig {
            readable: vec!["$CODEBASE".into()],
            writable: vec!["$CODEBASE".into()],
            ..Default::default()
        };
        let codebase = Path::new("/repo/myproject");
        let scope = super::ceiling::compute_scope_nofs(
            ToolAccess {
                reads: true,
                writes: true,
                ..Default::default()
            },
            &cfg,
            codebase,
            Path::new("/tmp/jail"),
        )
        .unwrap();
        assert!(scope.readable.contains(&PathBuf::from("/repo/myproject")));
        assert!(scope.writable.contains(&PathBuf::from("/repo/myproject")));
    }

    #[test]
    fn injected_home_expands_tilde_paths() {
        use gait_types::config::SandboxConfig;
        use gait_types::types::ToolAccess;
        use std::path::Path;

        let cfg = SandboxConfig {
            readable: vec!["~/Documents".into()],
            ..Default::default()
        };
        let scope = super::ceiling::compute_scope_nofs_with_home(
            Path::new("/Users/injected"),
            ToolAccess {
                reads: true,
                ..Default::default()
            },
            &cfg,
            Path::new("/repo"),
            Path::new("/tmp/jail"),
        );
        assert!(scope
            .readable
            .contains(&PathBuf::from("/Users/injected/Documents")));
    }

    #[test]
    fn missing_platform_home_is_a_typed_error() {
        use gait_platform::{Platform, PlatformKind};
        use gait_types::config::SandboxConfig;
        use gait_types::types::ToolAccess;
        use std::ffi::OsString;
        use std::path::Path;

        struct NoHome;

        impl Platform for NoHome {
            fn kind(&self) -> PlatformKind {
                PlatformKind::MacOs
            }

            fn home_dir(&self) -> Option<PathBuf> {
                None
            }

            fn config_dir(&self) -> Option<PathBuf> {
                None
            }

            fn data_dir(&self) -> Option<PathBuf> {
                None
            }

            fn cache_dir(&self) -> Option<PathBuf> {
                None
            }

            fn env(&self, _name: &str) -> Option<OsString> {
                None
            }
        }

        let error = super::ceiling::compute_scope_nofs_with_platform(
            &NoHome,
            ToolAccess::default(),
            &SandboxConfig::default(),
            Path::new("/repo"),
            Path::new("/tmp/jail"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "cannot expand sandbox paths: user home directory is unavailable"
        );
    }

    // ── compute_scope_nofs tests ──────────────────────────────────────────────

    #[test]
    fn compute_scope_nofs_read_tool_gets_readable_paths() {
        use gait_types::config::SandboxConfig;
        use gait_types::types::ToolAccess;
        use std::path::Path;
        let cfg = SandboxConfig::default();
        let scope = super::ceiling::compute_scope_nofs(
            ToolAccess {
                reads: true,
                ..Default::default()
            },
            &cfg,
            Path::new("/repo/sub/../src"), // deliberately un-normalized — passed as-given to verify compute_scope_nofs stores the codebase path verbatim (no normalization inside)
            Path::new("/tmp/jail"),
        )
        .unwrap();
        // The codebase path is used as-given (no canonicalize call)
        assert!(scope
            .readable
            .iter()
            .any(|p| p == Path::new("/repo/sub/../src")));
        assert!(scope.writable.is_empty());
    }

    #[test]
    fn compute_scope_nofs_write_tool_gets_writable() {
        use gait_types::config::SandboxConfig;
        use gait_types::types::ToolAccess;
        use std::path::{Path, PathBuf};
        let cfg = SandboxConfig::default();
        let scope = super::ceiling::compute_scope_nofs(
            ToolAccess {
                reads: true,
                writes: true,
                ..Default::default()
            },
            &cfg,
            Path::new("/repo"),
            Path::new("/tmp/jail"),
        )
        .unwrap();
        assert!(scope.writable.contains(&PathBuf::from("/repo")));
        assert!(scope.writable.contains(&PathBuf::from("/tmp/jail")));
    }

    #[test]
    fn compute_scope_delegates_to_nofs() {
        // compute_scope_nofs produces same shape (count, read_all) as compute_scope.
        // The actual path values may differ when the OS has symlinks (e.g. /tmp →
        // /private/tmp on macOS), so we only compare structure, not exact paths.
        use gait_types::config::SandboxConfig;
        use gait_types::types::ToolAccess;
        use std::path::Path;
        let cfg = SandboxConfig::default();
        let access = ToolAccess {
            reads: true,
            writes: true,
            ..Default::default()
        };
        let codebase = Path::new("/tmp");
        let jail = Path::new("/tmp/jail");
        let via_full = super::ceiling::compute_scope(access, &cfg, codebase, jail).unwrap();
        let via_nofs = super::ceiling::compute_scope_nofs(access, &cfg, codebase, jail).unwrap();
        assert_eq!(via_full.writable.len(), via_nofs.writable.len());
        assert_eq!(via_full.readable.len(), via_nofs.readable.len());
        assert_eq!(via_full.read_all, via_nofs.read_all);
    }

    #[test]
    fn deny_policy_default_is_empty() {
        let d = DenyPolicy::default();
        assert!(d.subpaths.is_empty());
        assert!(d.globs.is_empty());
    }

    #[test]
    fn sandbox_scope_default_has_empty_deny() {
        let s = SandboxScope::default();
        assert!(s.read_deny.subpaths.is_empty());
        assert!(s.read_deny.globs.is_empty());
        assert!(s.write_deny.subpaths.is_empty());
        assert!(s.write_deny.globs.is_empty());
    }

    #[test]
    fn split_deny_patterns_separates_literal_paths_from_globs() {
        let patterns = vec![
            "/etc/secrets".to_string(), // no glob metachar -> subpath
            "**/.env*".to_string(),     // has * -> glob
            "~/.ssh/**".to_string(),    // plain dir + /** -> subpath
            "~/.ssh*/**".to_string(),   // metachar before /** -> glob
        ];
        let split = super::ceiling::split_deny_patterns(&patterns);
        assert_eq!(
            split.subpaths,
            vec![
                std::path::PathBuf::from("/etc/secrets"),
                std::path::PathBuf::from("~/.ssh"),
            ]
        );
        assert_eq!(
            split.globs,
            vec!["**/.env*".to_string(), "~/.ssh*/**".to_string()]
        );
    }

    struct DenyRow(&'static str, &'static str, bool);

    /// The shared table of (pattern, path, should-match) rows used by both
    /// matcher tests. It covers every supported shape: leading `**/`, an
    /// anchored literal prefix, and a trailing `/**` subtree — each with a
    /// matching and a non-matching path.
    fn deny_glob_table() -> Vec<DenyRow> {
        vec![
            DenyRow("**/.env", "/a/b/c/.env", true),
            DenyRow("**/.env", "/.env", true),
            DenyRow("**/.env", "/a/.envx", false),
            DenyRow("**/*.jwk", "/x/y/k.jwk", true),
            DenyRow("**/*.jwk", "/x/y/k.jwkx", false),
            DenyRow("/h/.gait-*/auth.json", "/h/.gait-a/auth.json", true),
            DenyRow("/h/.gait-*/auth.json", "/h/.gait-a/b/auth.json", false),
            DenyRow("**/*.key", "/a/key", false),
            // A glob class negated with `[!..]` must deny by exclusion, and
            // `]` as the first class character is a literal: the SBPL regex
            // has to agree with `DenyGlob::matches` on both.
            DenyRow("**/[!a]*.key", "/x/b.key", true),
            DenyRow("**/[!a]*.key", "/x/a.key", false),
            DenyRow("**/[]a]*.key", "/x/].key", true),
            // A leading `]` in a class is a literal member in both the glob
            // matcher and the POSIX ERE, so the class here is {'], a'}.
            DenyRow("**/[]a]*.key", "/x/z.key", false),
            // Trailing `/**`: the base directory itself plus everything
            // beneath it.
            DenyRow("/h/.structmux-*/**", "/h/.structmux-a", true),
            DenyRow("/h/.structmux-*/**", "/h/.structmux-a/x/y", true),
            DenyRow("/h/.structmux-*/**", "/h/otherstructmux/x", false),
        ]
    }

    /// The golden SBPL regex for each pattern in [`deny_glob_table`]. The gold
    /// strings are the agreement check (`regex` is not a dev-dependency of
    /// this crate, so there is no ERE engine to run here).
    fn golden_sbpl_regex(pattern: &str) -> String {
        match pattern {
            "**/.env" => r#"^.*/\.env(/.*)?$"#.to_string(),
            "**/*.jwk" => r#"^.*/[^/]*\.jwk(/.*)?$"#.to_string(),
            "**/*.key" => r#"^.*/[^/]*\.key(/.*)?$"#.to_string(),
            "**/[!a]*.key" => r#"^.*/[^a][^/]*\.key(/.*)?$"#.to_string(),
            "**/[]a]*.key" => r#"^.*/[]a][^/]*\.key(/.*)?$"#.to_string(),
            // An anchored shape canonicalises its literal prefix, exactly as
            // the subpath rules do.
            "/h/.gait-*/auth.json" => {
                let canon = std::fs::canonicalize("/h").unwrap_or_else(|_| "/h".into());
                format!(r#"^{}/\.gait-[^/]*/auth\.json(/.*)?$"#, canon.to_string_lossy())
            }
            "/h/.structmux-*/**" => {
                let canon = std::fs::canonicalize("/h").unwrap_or_else(|_| "/h".into());
                format!(r#"^{}/\.structmux-[^/]*(/.*)?$"#, canon.to_string_lossy())
            }
            other => panic!("no golden regex for {other:?}"),
        }
    }

    #[test]
    fn deny_glob_table_matches_expected_paths() {
        use super::ceiling::compile_deny_glob;

        for DenyRow(pattern, path, expected) in deny_glob_table() {
            let g = compile_deny_glob(pattern)
                .unwrap_or_else(|| panic!("pattern {pattern:?} must compile"));
            assert_eq!(
                g.matches(Path::new(path)),
                expected,
                "pattern {pattern:?} vs path {path:?}"
            );
            // pattern() keeps the original string, canonicalisation is
            // internal to the compiled pattern only.
            assert_eq!(g.pattern(), pattern);
        }
    }

    #[test]
    fn the_matcher_and_the_sbpl_regex_agree_on_a_table_of_paths() {
        use super::ceiling::compile_deny_glob;
        use super::sbpl::glob_to_sbpl_regex;

        // The SBPL regex derived from the same pattern has to agree with
        // `DenyGlob::matches` AND `DenyGlob::covers` (the file-tool subtree
        // check), so every row pins all three.
        for DenyRow(pattern, path, expected) in deny_glob_table() {
            let g = compile_deny_glob(pattern)
                .unwrap_or_else(|| panic!("pattern {pattern:?} must compile"));
            assert_eq!(
                g.matches(Path::new(path)),
                expected,
                "matches: pattern {pattern:?} vs path {path:?}"
            );
            assert_eq!(
                g.covers(Path::new(path)),
                expected,
                "covers: pattern {pattern:?} vs path {path:?}"
            );
            let re = glob_to_sbpl_regex(&g)
                .unwrap_or_else(|| panic!("pattern {pattern:?} must yield an SBPL regex"));
            assert_eq!(re, golden_sbpl_regex(pattern), "pattern {pattern:?}");
        }
    }

    #[test]
    fn unsupported_deny_globs_lists_a_middle_double_star() {
        use super::ceiling::{compile_deny_glob, unsupported_deny_globs};
        let globs = vec![
            "/a/**/b".to_string(),
            "**/.env".to_string(),
            "/x/*.key".to_string(),
        ];
        assert_eq!(unsupported_deny_globs(&globs), vec!["/a/**/b".to_string()]);
        assert!(compile_deny_glob("/a/**/b").is_none());
    }

    #[test]
    fn a_trailing_double_star_deny_is_supported() {
        use super::ceiling::{compile_deny_glob, unsupported_deny_globs};
        // The spec shape `~/.structmux-*/**`: a trailing `/**` is supported and
        // means the base directory itself plus everything beneath it — the
        // same subtree semantics the plain-subpath form gets.
        let g = compile_deny_glob("/h/.structmux-*/**")
            .unwrap_or_else(|| panic!("trailing /** must compile"));
        assert!(g.matches(Path::new("/h/.structmux-a")));
        assert!(g.matches(Path::new("/h/.structmux-a/x")));
        assert!(g.matches(Path::new("/h/.structmux-a/x/y/z")));
        assert!(!g.matches(Path::new("/h/other/x")));
        assert!(!g.matches(Path::new("/h/otherstructmux/x")));
        // A trailing `/**` is a supported shape, so it is not reported.
        let globs = vec!["/h/.structmux-*/**".to_string(), "/a/**/b".to_string()];
        assert_eq!(unsupported_deny_globs(&globs), vec!["/a/**/b".to_string()]);
    }

    #[test]
    fn a_glob_with_no_literal_first_segment_is_reported_unsupported() {
        use super::ceiling::{compile_deny_glob, unsupported_deny_globs};
        let globs = vec!["*/.env".to_string(), "/a/**/b".to_string()];
        // Loud: reported as unsupported, not silently dropped.
        assert_eq!(
            unsupported_deny_globs(&globs),
            vec!["*/.env".to_string(), "/a/**/b".to_string()]
        );
        // And rejected by the compiler, so the file-tool fallback applies.
        assert!(compile_deny_glob("*/.env").is_none());
    }

    #[test]
    fn split_deny_patterns_with_home_expands_tilde_and_codebase() {
        let patterns = vec![
            "~/.ssh/**".to_string(),
            "$CODEBASE/secret".to_string(),
            "/abs/x".to_string(),
        ];
        let split = super::ceiling::split_deny_patterns_with_home(
            &patterns,
            Some(std::path::Path::new("/h")),
            std::path::Path::new("/c"),
        )
        .unwrap();
        assert!(split.globs.is_empty());
        assert_eq!(
            split.subpaths,
            vec![
                std::path::PathBuf::from("/h/.ssh"),
                std::path::PathBuf::from("/c/secret"),
                std::path::PathBuf::from("/abs/x"),
            ]
        );
    }

    #[test]
    fn split_deny_patterns_with_home_none_rejects_tilde_entry() {
        let patterns = vec![
            "/abs/x".to_string(),
            "~/.ssh/**".to_string(),
            "$CODEBASE/s".to_string(),
        ];
        let err = super::ceiling::split_deny_patterns_with_home(
            &patterns,
            None,
            std::path::Path::new("/c"),
        )
        .unwrap_err();
        assert_eq!(err.entry, "~/.ssh/**");
    }

    #[test]
    fn split_deny_patterns_with_home_none_keeps_non_tilde_entries() {
        let patterns = vec![
            "/abs/x".to_string(),
            "$CODEBASE/s".to_string(),
            "**/*.pem".to_string(),
        ];
        let split = super::ceiling::split_deny_patterns_with_home(
            &patterns,
            None,
            std::path::Path::new("/c"),
        )
        .unwrap();
        assert_eq!(
            split.subpaths,
            vec![
                std::path::PathBuf::from("/abs/x"),
                std::path::PathBuf::from("/c/s"),
            ]
        );
        assert_eq!(split.globs, vec!["**/*.pem".to_string()]);
    }

    #[test]
    fn split_deny_patterns_with_home_none_rejects_bare_tilde_and_tilde_glob() {
        let err = super::ceiling::split_deny_patterns_with_home(
            &["~".to_string()],
            None,
            std::path::Path::new("/c"),
        )
        .unwrap_err();
        assert_eq!(err.entry, "~");

        let err = super::ceiling::split_deny_patterns_with_home(
            &["~/x/*".to_string()],
            None,
            std::path::Path::new("/c"),
        )
        .unwrap_err();
        assert_eq!(err.entry, "~/x/*");
    }
}

/// The paths a write allow inside a write deny keeps writable: for each
/// writable root and each allow, the one that lies inside the other (the allow
/// when it is under the root, the root when it is under the allow). An allow
/// with no related root adds nothing, so a sealed call never gains write to a
/// path it was not granted. Deduplicated, in first-seen order.
pub(crate) fn write_allows_within_denies(writable: &[PathBuf], allows: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for w in writable {
        for a in allows {
            let hit = if a.starts_with(w) {
                a
            } else if w.starts_with(a) {
                w
            } else {
                continue;
            };
            if !out.contains(hit) {
                out.push(hit.clone());
            }
        }
    }
    out
}

pub(crate) mod sbpl {
    //!
    //! Profile structure modeled after Chromium's sandbox policies.
    //!
    //! Note (correction #6): path canonicalization happens in the brain (scope
    //! construction), not here. We emit paths verbatim.

    use super::{NetworkPolicy, SandboxScope};
    use std::fmt::Write;

    /// Minimum set of read-only paths a sealed macOS process needs to exec,
    /// resolve DNS, and do TLS. These are emitted as `(allow file-read* (subpath …))`
    /// (or `(literal …)` for the root entry) when `scope.read_all` is false
    /// (confined-read mode, Phase 2d+).
    ///
    /// Derived from the Codex sandbox baseline and validated on Darwin 24.5.0 by
    /// iterating C-based SBPL tests until `sh -c "echo hi"` exits 0.
    ///
    /// Key findings:
    /// - `/usr` (full subtree) is required — narrowing to `/usr/lib` etc. is not enough;
    ///   dyld walks the whole `/usr` tree for shared cache probing.
    /// - `"/"` (root literal, NOT subpath) is required for `getcwd()` and path resolution;
    ///   without it, processes receive SIGABRT even with all other paths allowed.
    /// - `/private` (full subtree) covers `/private/var`, `/private/tmp`, `/private/etc`.
    /// - `/var` is needed as the non-canonical alias (symlink to `/private/var`).
    /// - `/Library` (full subtree) covers Frameworks, Preferences, Apple sub-trees.
    /// - The dyld shared cache on macOS 13+ Sequoia lives under
    ///   `/System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld/`, covered by `/System`.
    /// - `/private/var/db/dyld` no longer exists on macOS Sequoia; kept as comment only.
    #[cfg(target_os = "macos")]
    fn platform_read_defaults() -> &'static [&'static str] {
        &[
            // Root directory literal — required for getcwd() and path resolution by dyld/sh.
            // Must be emitted as (literal "/") not (subpath "/").  Sentinel: prefix with "@".
            "@/", // /usr (full): dyld, libc, bin, sbin, libexec, share, etc.
            "/usr",
            // System frameworks: Foundation, CoreFoundation, PrivateFrameworks, dyld cache.
            // On macOS Sequoia the dyld shared cache is under:
            //   /System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld/
            "/System",
            // /Library (full): Frameworks, Preferences, Apple, LaunchDaemons, etc.
            "/Library",
            // Standard executables — /bin and /sbin are separate mount points on macOS.
            "/bin", "/sbin",
            // /private (full): /private/var (db, folders, run, tmp), /private/etc, /private/tmp.
            "/private",
            // /var as the non-canonical symlink alias (→ /private/var).
            // Seatbelt matches pre-symlink-resolution paths for some operations.
            "/var", // /etc as the non-canonical symlink alias (→ /private/etc).
            "/etc",
            // /dev: device nodes (null, urandom, tty, fd, ptmx, dtracehelper).
            "/dev",
            // NOTE: /tmp and /private/tmp are intentionally NOT in read defaults.
            // Processes that need to write temp files get explicit writable scope entries.
            // Omitting /tmp allows tests to use /tmp as a confidentiality-test sentinel
            // (out-of-scope reads should be denied).
        ]
    }

    /// On non-macOS platforms SBPL is never applied, so no platform defaults are needed.
    /// The `else` branch in `build_sbpl` still compiles correctly, yielding an empty list.
    #[cfg(not(target_os = "macos"))]
    fn platform_read_defaults() -> &'static [&'static str] {
        &[]
    }

    /// Escape a path string for embedding in an SBPL double-quoted literal.
    /// Escapes backslash and double-quote (the only SBPL-significant chars in a path).
    fn sbpl_escape(path: &std::path::Path) -> String {
        sbpl_escape_str(&path.to_string_lossy())
    }

    /// Escape a string for embedding in an SBPL double-quoted literal.
    /// Escapes backslash and double-quote (the only SBPL-significant chars in a path).
    pub(crate) fn sbpl_escape_str(s: &str) -> String {
        s.replace('\\', "\\\\")
            .replace('"', "\\\"")
    }

    /// Escape one character that is a POSIX ERE metacharacter.
    fn escape_ere_char(c: char) -> String {
        match c {
            '.' | '+' | '(' | ')' | '{' | '}' | '|' | '^' | '$' | '\\' | '*' | '?' | '[' => {
                format!("\\{c}")
            }
            _ => c.to_string(),
        }
    }

    /// Escape every POSIX ERE metacharacter in a literal string.
    pub(crate) fn escape_ere_str(s: &str) -> String {
        s.chars().map(escape_ere_char).collect()
    }

    /// Translate one glob path segment to a POSIX ERE fragment: `*` never
    /// crosses `/`, `?` is one non-separator char, `[..]` classes pass
    /// through, every other ERE metacharacter is escaped.
    fn glob_segment_to_ere(segment: &str) -> String {
        let mut out = String::new();
        let mut chars = segment.chars();
        while let Some(c) = chars.next() {
            match c {
                '*' => out.push_str("[^/]*"),
                '?' => out.push_str("[^/]"),
                '[' => {
                    out.push('[');
                    for c in chars.by_ref() {
                        // A leading `!` in a glob class is negation, which
                        // POSIX ERE writes as `^`; a leading `]` is a literal
                        // `]` inside the class (it must not close it).
                        if out.len() == 1 {
                            if c == '!' {
                                out.push('^');
                                continue;
                            }
                            if c == ']' {
                                // POSIX ERE also takes a `]` in first
                                // position as a literal class member,
                                // so it passes through unescaped.
                                out.push(c);
                                continue;
                            }
                        }
                        out.push(c);
                        if c == ']' {
                            break;
                        }
                    }
                }
                _ => out.push_str(&escape_ere_char(c)),
            }
        }
        out
    }

    /// Derive an anchored POSIX ERE from a deny glob, ending in `(/.*)?$` so
    /// a matched directory is denied together with its whole subtree (the
    /// same wholesale denial Linux gives it).
    ///
    /// - A leading `**/` becomes `.*/` (any depth), with no path prefix.
    /// - Otherwise the non-glob leading path prefix is canonicalised exactly
    ///   as the subpath rules are (so `/var` vs `/private/var` and symlinked
    ///   prefixes cannot bypass the deny); a pattern whose first segment
    ///   already contains a metacharacter has no usable anchor and yields
    ///   `None`.
    /// - `*` becomes `[^/]*`, `?` becomes `[^/]`, `[..]` classes pass
    ///   through, and every other regex metacharacter is escaped.
    ///
    /// The returned string is NOT yet SBPL-escaped; callers embed it with
    /// [`sbpl_escape_str`].
    pub fn glob_to_sbpl_regex(glob: &super::ceiling::DenyGlob) -> Option<String> {
        let pattern = glob.pattern();
        let mut comps: Vec<&str> = pattern.split('/').collect();
        // `dir/**` (including a dir whose name has a wildcard) means "the
        // directory and everything under it": drop the `**`, the trailing
        // `(/.*)?` already covers the subtree.
        if comps.last() == Some(&"**") {
            comps.pop();
        }
        let mut re = String::from("^");
        if comps.first() == Some(&"**") {
            re.push_str(".*/");
            let segs: Vec<String> = comps[1..].iter().map(|c| glob_segment_to_ere(c)).collect();
            re.push_str(&segs.join("/"));
        } else {
            let is_meta = |c: &str| c.contains(['*', '?', '[']);
            let split = comps.iter().position(|c| is_meta(c)).unwrap_or(comps.len());
            if split == 0 {
                // No literal leading path to anchor on: the kernel rule could
                // not be pinned to the configured tree.
                return None;
            }
            let prefix = comps[..split].join("/");
            let prefix_path = std::path::Path::new(&prefix);
            let canon =
                std::fs::canonicalize(prefix_path).unwrap_or_else(|_| prefix_path.to_path_buf());
            re.push_str(&escape_ere_str(&canon.to_string_lossy()));
            let segs: Vec<String> = comps[split..].iter().map(|c| glob_segment_to_ere(c)).collect();
            if !segs.is_empty() {
                re.push('/');
                re.push_str(&segs.join("/"));
            }
        }
        re.push_str("(/.*)?$");
        Some(re)
    }

    /// Emit one glob deny as an SBPL regex rule, if the glob compiles and has
    /// a usable anchor. Globs that do not compile emit nothing.
    fn emit_glob_regex_deny(s: &mut String, glob: &str, ops: &str) {
        let Some(dg) = super::ceiling::compile_deny_glob(glob) else {
            return;
        };
        let Some(re) = glob_to_sbpl_regex(&dg) else {
            return;
        };
        writeln!(s, "(deny {} (regex #\"{}\"))", ops, sbpl_escape_str(&re)).unwrap();
    }

    /// Build a macOS Seatbelt SBPL profile string from a [`SandboxScope`].
    ///
    /// Pure: no I/O, no FFI. Same input → same output on every platform.
    pub fn build_sbpl(scope: &SandboxScope) -> String {
        let mut s = String::new();
        writeln!(s, "(version 1)").unwrap();
        writeln!(s, "(deny default)").unwrap();

        // exec + fork so the shell can run subprocesses (they inherit this seal).
        writeln!(s, "(allow process-exec)").unwrap();
        writeln!(s, "(allow process-fork)").unwrap();
        // process-info* and signal are required for any parent↔child coordination
        // (waitpid, kill, getpid, etc.). Without these, spawned subprocesses may
        // receive SIGABRT when the sandbox policy denies the credential lookup.
        writeln!(s, "(allow process-info* (target same-sandbox))").unwrap();
        writeln!(s, "(allow signal (target same-sandbox))").unwrap();
        writeln!(s, "(allow sysctl-read)").unwrap();

        // IOKit: RootDomainUserClient is queried by CoreFoundation/libSystem at
        // startup; denying it causes SIGABRT on Darwin 24.5+.
        #[cfg(target_os = "macos")]
        writeln!(
            s,
            r#"(allow iokit-open (iokit-registry-entry-class "RootDomainUserClient"))"#
        )
        .unwrap();

        // Mach services required by libSystem / CoreFoundation at process startup.
        // opendirectoryd.libinfo: getpwuid/getgrgid credential lookups (bash, dyld).
        // cfprefsd: CoreFoundation user-preference process; accessed even in non-GUI apps.
        // cfprefsd.agent (local-name): per-user agent variant.
        // system.logger + logd: logging plumbing (libSystem calls these at init).
        #[cfg(target_os = "macos")]
        {
            writeln!(s, r#"(allow mach-lookup"#).unwrap();
            writeln!(
                s,
                r#"  (global-name "com.apple.system.opendirectoryd.libinfo")"#
            )
            .unwrap();
            writeln!(
                s,
                r#"  (global-name "com.apple.system.DirectoryService.libinfo_v1")"#
            )
            .unwrap();
            writeln!(s, r#"  (global-name "com.apple.cfprefsd.daemon")"#).unwrap();
            writeln!(s, r#"  (global-name "com.apple.cfprefsd.agent")"#).unwrap();
            writeln!(s, r#"  (local-name "com.apple.cfprefsd.agent")"#).unwrap();
            writeln!(s, r#"  (global-name "com.apple.logd")"#).unwrap();
            writeln!(s, r#"  (global-name "com.apple.system.logger")"#).unwrap();
            writeln!(s, r#")"#).unwrap();
        }

        // User preferences (CFPreferences): libSystem reads these at startup.
        #[cfg(target_os = "macos")]
        {
            writeln!(s, "(allow user-preference-read)").unwrap();
            writeln!(
                s,
                r#"(allow ipc-posix-shm-read* (ipc-posix-name-prefix "apple.cfprefs."))"#
            )
            .unwrap();
            writeln!(s, "(allow ipc-posix-sem)").unwrap();
        }

        // MAC policy syscalls needed for firmlink resolution and sandbox queries.
        #[cfg(target_os = "macos")]
        {
            writeln!(
                s,
                r#"(allow system-mac-syscall (mac-policy-name "vnguard"))"#
            )
            .unwrap();
            writeln!(
                s,
                r#"(allow system-mac-syscall (require-all (mac-policy-name "Sandbox") (mac-syscall-number 67)))"#
            )
            .unwrap();
        }

        // File-map-executable: required by dyld to map framework binaries.
        // Blanket allow (not path-restricted) because dyld maps binaries from many
        // locations including /usr, /System, /Library, /bin, /sbin, and scope paths.
        // Restricting to named subpaths causes SIGABRT in practice (Darwin 24.5.0).
        #[cfg(target_os = "macos")]
        writeln!(s, "(allow file-map-executable)").unwrap();

        // Terminal and standard file descriptor access for shell subprocesses.
        // /dev/tty: required by many programs (even in non-interactive mode for ioctl checks).
        // /dev/fd/*: used by sh for /dev/stdin etc.
        #[cfg(target_os = "macos")]
        {
            writeln!(s, r#"(allow file-read* file-write* (literal "/dev/tty"))"#).unwrap();
            writeln!(s, r#"(allow file-read* file-write* (literal "/dev/ptmx"))"#).unwrap();
            writeln!(
                s,
                r#"(allow file-read* file-write-data (subpath "/dev/fd"))"#
            )
            .unwrap();
            writeln!(s, r#"(allow file-read-metadata (subpath "/dev"))"#).unwrap();
        }

        // Reads. Phase 2b blanket-allows reads when read_all=true.
        // Phase 2d (confined-read): when read_all=false, emit per-path subpath
        // rules for platform defaults + scope.readable instead of a blanket allow.
        if scope.read_all {
            writeln!(s, "(allow file-read*)").unwrap();
        } else {
            // Platform defaults: paths every sealed macOS process must read to exec,
            // resolve DNS, and do TLS. Empty on non-macOS (SBPL never applied there).
            // Entries prefixed with "@" are emitted as (literal …) instead of (subpath …).
            // Currently only "@/" uses this — root directory must be a literal, not subpath.
            for root in platform_read_defaults() {
                if let Some(path) = root.strip_prefix('@') {
                    writeln!(s, r#"(allow file-read* (literal "{path}"))"#).unwrap();
                } else {
                    writeln!(s, r#"(allow file-read* (subpath "{root}"))"#).unwrap();
                }
            }
            // Explicit scope paths (canonicalized by caller or best-effort here).
            for p in &scope.readable {
                let c = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
                writeln!(s, r#"(allow file-read* (subpath "{}"))"#, sbpl_escape(&c)).unwrap();
            }
            // Broad stat/readdir — needed by many tools even when read content is restricted.
            writeln!(s, "(allow file-read-metadata)").unwrap();
        }

        // Writes (and reads under writable, so tools can read what they write).
        // Canonicalize writable paths so symlinks in the path (e.g. /var → /private/var
        // on macOS) are resolved to the kernel-visible path before embedding in the profile.
        for p in &scope.writable {
            let c = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
            writeln!(
                s,
                r#"(allow file-write* file-read* (subpath "{}"))"#,
                sbpl_escape(&c)
            )
            .unwrap();
        }

        // Deny subpaths win over every allow above (Seatbelt: the last matching
        // rule decides), so they are emitted after the read and write allows.
        for p in &scope.read_deny.subpaths {
            let c = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
            writeln!(
                s,
                r#"(deny file-read* file-write* (subpath "{}"))"#,
                sbpl_escape(&c)
            )
            .unwrap();
        }
        for p in &scope.write_deny.subpaths {
            let c = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
            writeln!(s, r#"(deny file-write* (subpath "{}"))"#, sbpl_escape(&c)).unwrap();
        }

        // Deny globs become anchored regex rules, emitted after the subpath
        // denies (last match wins). Kernel-enforced at open time, so files
        // created after scope construction are covered too. Globs that do not
        // compile, or have no usable anchor, emit nothing.
        for g in &scope.read_deny.globs {
            emit_glob_regex_deny(&mut s, g, "file-read* file-write*");
        }
        for g in &scope.write_deny.globs {
            emit_glob_regex_deny(&mut s, g, "file-write*");
        }

        // Allows inside a write deny come after every deny (last match wins).
        let canon_all = |ps: &[std::path::PathBuf]| -> Vec<std::path::PathBuf> {
            ps.iter()
                .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
                .collect()
        };
        let roots = canon_all(&scope.writable);
        let allows = canon_all(&scope.write_allow_in_deny);
        for p in super::write_allows_within_denies(&roots, &allows) {
            writeln!(
                s,
                r#"(allow file-write* file-read* (subpath "{}"))"#,
                sbpl_escape(&p)
            )
            .unwrap();
        }

        // /dev/null always writable for output redirection.
        writeln!(s, r#"(allow file-write-data (literal "/dev/null"))"#).unwrap();

        // Network. DNS stanza required for hostname resolution (correction #3):
        // omitting system-socket/mach-lookup mDNSResponder makes DNS fail
        // (connect times out). Validated on Darwin 24.5.0.
        match &scope.network {
            NetworkPolicy::Deny => {}
            NetworkPolicy::All => {
                writeln!(s, "(allow network-outbound)").unwrap();
                writeln!(s, "(allow network-inbound)").unwrap();
                writeln!(s, "(allow system-socket)").unwrap();
                writeln!(
                    s,
                    r#"(allow mach-lookup (global-name "com.apple.mDNSResponder"))"#
                )
                .unwrap();
                // TLS cert-chain validation is an XPC call to trustd, not a file
                // read — without this, DNS/TCP succeed but every HTTPS handshake
                // fails with a generic CERTIFICATE_VERIFY_FAILED.
                writeln!(s, r#"(allow mach-lookup (global-name "com.apple.trustd"))"#).unwrap();
            }
            NetworkPolicy::Hosts(_hosts) => {
                // SBPL host-granular filtering is limited. v1 = allow all egress
                // when an allowlist is present; rely on app-level webfetch host
                // check (spec §4). Documented.
                writeln!(s, "(allow network-outbound)").unwrap();
                writeln!(s, "(allow system-socket)").unwrap();
                writeln!(
                    s,
                    r#"(allow mach-lookup (global-name "com.apple.mDNSResponder"))"#
                )
                .unwrap();
                writeln!(s, r#"(allow mach-lookup (global-name "com.apple.trustd"))"#).unwrap();
            }
        }

        // Local loopback bind: a distinct Seatbelt operation from network-inbound/
        // outbound above — binding a port (bind()) is gated separately from
        // sending/receiving on it. Without this, any local dev/test server (e.g.
        // Flutter's test runner VM-service/HTTP server) fails with EPERM on
        // bind() regardless of the network policy in effect, since network-inbound
        // alone does not cover the bind() syscall itself. Scoped to loopback
        // only ("localhost:*") — this grants no reach beyond the local machine,
        // so it's independent of (and orthogonal to) `scope.network`'s tier.
        if scope.local_bind {
            writeln!(s, r#"(allow network-bind (local ip "localhost:*"))"#).unwrap();
        }

        s
    }
}

#[cfg(test)]
#[allow(unused_imports)]
pub(crate) use sbpl::build_sbpl;

pub mod ceiling {
    //!
    //! Pure ceiling computation for one tool call's sandbox scope.
    //!
    //! Inputs: the tool's `ToolAccess` (what it needs), the user's `SandboxConfig`
    //! (what's globally permitted), the codebase root, and the per-runner temp jail.
    //! Output: a `SandboxScope` that is *bounded* by both — the config can only widen,
    //! the access flags can only narrow. No I/O, no FFI: same inputs → same output.

    use super::{DenyPolicy, NetworkPolicy, SandboxScope};
    use gait_platform::{NativePlatform, Platform};
    use gait_types::config::{NetworkConfig, SandboxConfig};
    use gait_types::types::ToolAccess;
    use std::path::{Path, PathBuf};

    /// A compiled deny glob: the only glob matcher for deny policies.
    /// `*` and `?` never cross a `/` (`require_literal_separator: true`), so
    /// `~/.gait-*/auth.json` matches `/h/.gait-a/auth.json` but not
    /// `/h/.gait-a/b/auth.json`. Matching is case-sensitive and a leading dot
    /// needs no literal-dot prefix.
    pub struct DenyGlob {
        pattern: String,
        compiled: glob::Pattern,
        // The literal prefix before the first metacharacter, canonicalised and
        // regex-escaped (empty for a leading `**/` pattern, which has no
        // anchor). Anchored patterns match canonical paths, so a deny reached
        // through a symlinked HOME or codebase still matches.
        anchored_prefix: String,
        subtree: bool,
    }

    impl DenyGlob {
        /// The only matcher: does this deny glob match `path`?
        pub fn matches(&self, path: &Path) -> bool {
            if self.subtree {
                // Trailing `/**`: the base directory itself plus everything
                // beneath it. The `glob` crate's `a/**` does not match `a`
                // itself, so match the stripped base against the path or any
                // of its ancestors (component-wise `starts_with` cannot be
                // used: the base may contain wildcard segments).
                path.ancestors()
                    .any(|a| self.compiled.matches_path_with(a, DENY_GLOB_OPTIONS))
            } else {
                self.compiled.matches_path_with(path, DENY_GLOB_OPTIONS)
            }
        }

        /// The original pattern string.
        pub fn pattern(&self) -> &str {
            &self.pattern
        }

        /// Does this deny glob match `path` or any of its ancestors? Used by
        /// the file-tool check so a deny on a directory also denies everything
        /// inside it, even when the pattern names the directory with a
        /// wildcard or a trailing `/**`.
        pub fn covers(&self, path: &Path) -> bool {
            path.ancestors().any(|a| self.matches(a))
        }
    }

    const DENY_GLOB_OPTIONS: glob::MatchOptions = glob::MatchOptions {
        require_literal_separator: true,
        require_literal_leading_dot: false,
        case_sensitive: true,
    };

    /// A `**` component is supported as the leading `**/` and as a trailing
    /// `/**` (subtree semantics: the base directory itself plus everything
    /// beneath it). Anywhere else the shape is unsupported (reported by
    /// [`unsupported_deny_globs`], rejected by [`compile_deny_glob`]).
    fn unsupported_deny_glob(pattern: &str) -> bool {
        let components: Vec<&str> = pattern.split('/').collect();
        let trailing = components.len() > 1 && components.last() == Some(&"**");
        components.iter().enumerate().any(|(i, c)| {
            *c == "**"
                && !(i == 0 && components.len() > 1)
                && !(trailing && i == components.len() - 1)
        })
    }

    /// Compile one deny glob. Returns `None` for an unsupported shape (a `**`
    /// anywhere except as the leading `**/` or trailing `/**` component) or a
    /// pattern that does not compile.
    pub fn compile_deny_glob(pattern: &str) -> Option<DenyGlob> {
        if unsupported_deny_glob(pattern) {
            return None;
        }
        if !has_literal_first_segment(pattern) {
            return None;
        }
        // A trailing `/**` is supported, but the `glob` crate's `a/**` does not
        // match `a` itself. Strip it and match the remainder with subtree
        // semantics instead.
        let mut subtree = false;
        let mut base = pattern;
        if let Some(dir) = base.strip_suffix("/**") {
            if !dir.is_empty() {
                subtree = true;
                base = dir;
            }
        }
        // Canonicalise the literal prefix (the part before the first segment
        // with a metacharacter) and regex-escape it, the same way the SBPL
        // regex does. The Linux walk matches canonical paths, so
        // `~/.gait-*/auth.json` must still match when HOME is a symlink.
        let comps: Vec<&str> = base.split('/').collect();
        let is_meta = |c: &str| c.contains(['*', '?', '[']);
        let split = comps.iter().position(|c| is_meta(c)).unwrap_or(comps.len());
        let anchored_prefix = if split == 0 {
            String::new()
        } else {
            let prefix = comps[..split].join("/");
            let prefix_path = Path::new(&prefix);
            let canon =
                std::fs::canonicalize(prefix_path).unwrap_or_else(|_| prefix_path.to_path_buf());
            glob::Pattern::escape(&canon.to_string_lossy())
        };
        // Rebuild the compiled pattern from the canonicalised literal prefix
        // plus the untouched wildcard remainder.
        let effective = if split == 0 {
            base.to_string()
        } else if split == comps.len() {
            anchored_prefix.clone()
        } else {
            format!("{}/{}", anchored_prefix, comps[split..].join("/"))
        };
        let compiled = glob::Pattern::new(&effective).ok()?;
        Some(DenyGlob {
            pattern: pattern.to_string(),
            compiled,
            anchored_prefix,
            subtree,
        })
    }

    /// The deny globs whose shape is unsupported: a `**` anywhere except as the
    /// leading `**/` or trailing `/**` component, and a glob whose first
    /// segment has no literal path to anchor on (e.g. `*/.env`) — the SBPL
    /// layer cannot express it. The caller logs these; they would otherwise be
    /// silently dropped.
    pub fn unsupported_deny_globs(globs: &[String]) -> Vec<String> {
        globs
            .iter()
            .filter(|g| unsupported_deny_glob(g) || !has_literal_first_segment(g))
            .cloned()
            .collect()
    }

    /// Does the glob have a literal first `/`-separated segment to anchor on?
    /// A leading `**/` is its own anchor (any depth), so only a first segment
    /// with a single-star/`?`/`[` metacharacter counts as unanchorable.
    fn has_literal_first_segment(pattern: &str) -> bool {
        let first = pattern.split('/').next().unwrap_or("");
        first == "**" || !first.contains(['*', '?', '['])
    }

    #[derive(Debug, thiserror::Error, coded_error::CodedError)]
    #[coded(namespace = "gait.sandbox")]
    pub enum ScopePathError {
        #[error("cannot expand sandbox paths: user home directory is unavailable")]
        #[coded(code = "home_unavailable", class = Logical)]
        HomeUnavailable,
    }

    fn platform_home(platform: &dyn Platform) -> Result<PathBuf, ScopePathError> {
        platform.home_dir().ok_or(ScopePathError::HomeUnavailable)
    }

    /// Split a flat list of deny-config strings into exact subpaths vs. glob
    /// patterns. A plain path, or a plain path followed by `/**`, is a subpath:
    /// it is excluded wholesale, including everything beneath it. Anything else
    /// with a glob metacharacter (`*`, `?`, `[`) is a glob. Globs are applied
    /// only by the app-level checks; neither the macOS profile nor Landlock can
    /// express them. Public so hand.rs can call it when loading its local
    /// SandboxConfig.
    pub fn split_deny_patterns(patterns: &[String]) -> DenyPolicy {
        let is_glob = |s: &str| s.contains(['*', '?', '[']);
        let mut subpaths = Vec::new();
        let mut globs = Vec::new();
        for p in patterns {
            // `dir/**` means "everything under dir", the same as the plain path
            // `dir`. Landlock cannot apply globs, so keeping it a glob would leave
            // the most common deny form (`~/.config/**`) unenforced on Linux.
            match p.strip_suffix("/**") {
                Some(dir) if !dir.is_empty() && !is_glob(dir) => subpaths.push(PathBuf::from(dir)),
                _ if is_glob(p) => globs.push(p.clone()),
                _ => subpaths.push(PathBuf::from(p)),
            }
        }
        DenyPolicy { subpaths, globs }
    }

    /// [`split_deny_patterns`] after expanding each pattern through the same
    /// `expand_path_vars` used for the sandbox's readable/writable entries
    /// (`~/` -> home, `$CODEBASE` -> codebase). One expansion door for all
    /// path config; no second expander.
    ///
    /// With `Some(home)` the behaviour is exactly as before. With `None` the
    /// `$CODEBASE` expansion still happens, but a `~` entry (one that
    /// `expand_path_vars` would expand with the home) cannot be resolved, so
    /// the call is an error ([`DenyHomeUnresolved`] naming the first such
    /// entry) — fail closed instead of silently narrowing the policy.
    pub fn split_deny_patterns_with_home(
        patterns: &[String],
        home: Option<&Path>,
        codebase: &Path,
    ) -> Result<DenyPolicy, DenyHomeUnresolved> {
        if home.is_none() {
            for p in patterns {
                if p == "~" || p.starts_with("~/") {
                    return Err(DenyHomeUnresolved { entry: p.clone() });
                }
            }
        }
        let expanded: Vec<String> = patterns
            .iter()
            .map(|p| {
                expand_path_vars(p, home.unwrap_or(Path::new("")), codebase)
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        Ok(split_deny_patterns(&expanded))
    }

    /// A deny entry begins with `~` but the home directory could not be
    /// resolved: the entry would match nothing if used unexpanded, so the
    /// policy must fail closed instead of silently narrowing.
    #[derive(Debug, thiserror::Error)]
    #[error("deny entry {entry:?} starts with '~' but the home directory cannot be resolved (HOME is unset or not absolute and the platform has no home)")]
    pub struct DenyHomeUnresolved {
        pub entry: String,
    }

    /// The native platform's home directory, for callers that need to expand
    /// `~/` outside of scope computation.
    pub fn native_home() -> Result<PathBuf, ScopePathError> {
        platform_home(&NativePlatform)
    }

    /// Return the `ToolAccess` declared by the named builtin tool.
    /// Unknown tools get the zero value (no access) — they are brain-side control tools
    /// and must never run in a hand. This is the spine's authoritative source for scope
    /// computation; the brain's claimed scope is ignored.
    pub fn access_for_tool(tool_name: &str, cfg: &SandboxConfig) -> ToolAccess {
        let access = match tool_name {
            "read" | "grep" | "glob" | "ls" => ToolAccess {
                reads: true,
                ..Default::default()
            },
            "write" | "apply_patch" => ToolAccess {
                reads: true,
                writes: true,
                ..Default::default()
            },
            "shell" => ToolAccess {
                reads: true,
                writes: true,
                spawns: true,
                ..Default::default()
            },
            "webfetch" => ToolAccess {
                network: true,
                ..Default::default()
            },
            _ => ToolAccess::default(),
        };
        apply_tool_override(tool_name, cfg, access, false)
    }

    /// The single reader of the `cfg.tools` per-tool override map: applies the
    /// four `Option<bool>` override fields (`reads`, `writes`, `network`,
    /// `local_bind`; `spawns` has no override and is always preserved) on top of
    /// the built-in default `access` and returns the result.
    ///
    /// In replace mode (`narrow_only == false`, used by `access_for_tool`), each
    /// `Some(v)` sets the field to `v`. In narrow-only mode (`narrow_only == true`),
    /// only `Some(false)` clears a field; `Some(true)` and `None` leave it
    /// unchanged, so a tool can never be widened.
    pub fn apply_tool_override(
        tool_name: &str,
        cfg: &SandboxConfig,
        mut access: ToolAccess,
        narrow_only: bool,
    ) -> ToolAccess {
        if let Some(o) = cfg.tools.get(tool_name) {
            if let Some(reads) = o.reads {
                if !narrow_only || !reads {
                    access.reads = reads;
                }
            }
            if let Some(writes) = o.writes {
                if !narrow_only || !writes {
                    access.writes = writes;
                }
            }
            if let Some(network) = o.network {
                if !narrow_only || !network {
                    access.network = network;
                }
            }
            if let Some(local_bind) = o.local_bind {
                if !narrow_only || !local_bind {
                    access.local_bind = local_bind;
                }
            }
        }
        access
    }

    /// Compute the authoritative per-call scope for `tool_name` without trusting
    /// anything the brain claimed. The spine calls this after receiving an `Impulse`
    /// — it derives access from the builtin tool registry and intersects with config.
    /// A brain that sends a bogus claimed scope (e.g., `writable: ["/"]` on a read
    /// tool) cannot widen past what `access_for_tool` permits.
    pub fn bound_request(
        tool_name: &str,
        cfg: &SandboxConfig,
        codebase: &Path,
        jail: &Path,
    ) -> Result<SandboxScope, ScopePathError> {
        compute_scope(access_for_tool(tool_name, cfg), cfg, codebase, jail)
    }

    pub fn bound_request_with_home(
        home: &Path,
        tool_name: &str,
        cfg: &SandboxConfig,
        codebase: &Path,
        jail: &Path,
    ) -> SandboxScope {
        compute_scope_with_home(home, access_for_tool(tool_name, cfg), cfg, codebase, jail)
    }

    /// Compute the per-call sandbox scope ceiling.
    ///
    /// Base: `{codebase, temp_jail}` for reads + writes the tool needs.
    /// Extended with: config `readable` (always) and config `writable` (when writes
    /// are permitted by the tool). `~/` is tilde-expanded against the native
    /// home resolved at this boundary.
    /// Network: config `Off` always denies; `Hosts`/`All` honored only when
    /// `access.network` is true. `read_all` defaults to true in Phase 2b; Phase 2d
    /// will flip it to false and emit per-path subpath rules instead.
    ///
    /// Canonicalizes `codebase` via the filesystem. For a disk-free variant (e.g., the
    /// sealed brain's advisory pre-check), use [`compute_scope_nofs`] with a
    /// lexically-normalized codebase path.
    pub fn compute_scope(
        access: ToolAccess,
        cfg: &SandboxConfig,
        codebase: &Path,
        temp_jail: &Path,
    ) -> Result<SandboxScope, ScopePathError> {
        compute_scope_with_platform(&NativePlatform, access, cfg, codebase, temp_jail)
    }

    pub fn compute_scope_with_platform(
        platform: &dyn Platform,
        access: ToolAccess,
        cfg: &SandboxConfig,
        codebase: &Path,
        temp_jail: &Path,
    ) -> Result<SandboxScope, ScopePathError> {
        let home = platform_home(platform)?;
        Ok(compute_scope_with_home(
            &home, access, cfg, codebase, temp_jail,
        ))
    }

    pub fn compute_scope_with_home(
        home: &Path,
        access: ToolAccess,
        cfg: &SandboxConfig,
        codebase: &Path,
        temp_jail: &Path,
    ) -> SandboxScope {
        // Canonicalize codebase so the SBPL subpath matches what the kernel sees
        // (handles /tmp → /private/tmp on macOS and symlinks). temp_jail is already
        // canonicalized by the caller (synapse.rs) before it reaches here.
        let codebase = codebase
            .canonicalize()
            .unwrap_or_else(|_| codebase.to_path_buf());
        compute_scope_nofs_with_home(home, access, cfg, &codebase, temp_jail)
    }

    /// Like [`compute_scope`], but assumes `codebase` is already normalized and does
    /// NO filesystem access — for the sealed brain's pre-check. The seal path keeps
    /// using [`compute_scope`] (which canonicalizes, on the unsealed spine/hand side).
    pub fn compute_scope_nofs(
        access: ToolAccess,
        cfg: &SandboxConfig,
        codebase: &Path, // caller-normalized (e.g. via normalize_lexical)
        temp_jail: &Path,
    ) -> Result<SandboxScope, ScopePathError> {
        compute_scope_nofs_with_platform(&NativePlatform, access, cfg, codebase, temp_jail)
    }

    pub fn compute_scope_nofs_with_platform(
        platform: &dyn Platform,
        access: ToolAccess,
        cfg: &SandboxConfig,
        codebase: &Path,
        temp_jail: &Path,
    ) -> Result<SandboxScope, ScopePathError> {
        let home = platform_home(platform)?;
        Ok(compute_scope_nofs_with_home(
            &home, access, cfg, codebase, temp_jail,
        ))
    }

    pub fn compute_scope_nofs_with_home(
        home: &Path,
        access: ToolAccess,
        cfg: &SandboxConfig,
        codebase: &Path,
        temp_jail: &Path,
    ) -> SandboxScope {
        // Base readable + writable: codebase + temp_jail (bound by access).
        let mut readable: Vec<PathBuf> = Vec::new();
        let mut writable: Vec<PathBuf> = Vec::new();

        if access.reads {
            readable.push(codebase.to_path_buf());
            readable.push(temp_jail.to_path_buf());
        }
        if access.writes {
            writable.push(codebase.to_path_buf());
            writable.push(temp_jail.to_path_buf());
        }

        // Extend from config (expand "~/" and "$CODEBASE" in paths).
        // `"*"` is the open-read sentinel — it sets read_all=true and must not be
        // added as a literal path, so filter it out before expanding.
        let read_all = cfg.readable.iter().any(|r| r == "*");
        for p in cfg.readable.iter().filter(|r| *r != "*") {
            readable.push(expand_path_vars(p, home, codebase));
        }
        if access.writes {
            for p in &cfg.writable {
                writable.push(expand_path_vars(p, home, codebase));
            }
        }

        // Network policy from config (gated on tool access).
        let network = match &cfg.network {
            NetworkConfig::Off => NetworkPolicy::Deny,
            NetworkConfig::All => NetworkPolicy::All,
            NetworkConfig::Hosts(h) => {
                if access.network {
                    NetworkPolicy::Hosts(h.clone())
                } else {
                    NetworkPolicy::Deny
                }
            }
        };
        // If tool doesn't access network, deny regardless of config.
        let network = if access.network {
            network
        } else {
            NetworkPolicy::Deny
        };

        // Phase 2d: read_all is derived from config — only `"*"` in cfg.readable opens reads.
        // When read_all=false, codebase and temp_jail are already in `readable` (added above
        // when access.reads=true), so the SBPL confined-read subpath rules will cover them.
        SandboxScope {
            readable,
            writable,
            read_all,
            network,
            // Independent of `network`'s tier (Off/Hosts/All): binding a loopback
            // port grants no reach beyond the local machine, so it's gated purely
            // by the tool/whitelist access flag, not by the network policy.
            local_bind: access.local_bind,
            // Deny policy wiring lands in Task 7 (path-var expansion of cfg.deny).
            read_deny: DenyPolicy::default(),
            write_deny: DenyPolicy::default(),
            write_allow_in_deny: Vec::new(),
        }
    }

    /// Expand `~/` (home dir) and `$CODEBASE` (codebase root) in a config path string.
    fn expand_path_vars(p: &str, home: &Path, codebase: &Path) -> PathBuf {
        if let Some(rest) = p.strip_prefix("$CODEBASE/") {
            codebase.join(rest)
        } else if p == "$CODEBASE" {
            codebase.to_path_buf()
        } else if let Some(rest) = p.strip_prefix("~/") {
            home.join(rest)
        } else if p == "~" {
            home.to_path_buf()
        } else {
            PathBuf::from(p)
        }
    }

    #[cfg(test)]
    mod coded_error_tests {
        use super::ScopePathError;
        use coded_error::{CodedError, ErrorClass};

        const HOME_UNAVAILABLE_TEXT: &str =
            "cannot expand sandbox paths: user home directory is unavailable";

        #[test]
        fn scope_path_error_codes_are_unique() {
            coded_error::check_codes("gait.sandbox.", &[ScopePathError::ALL_CODES]).unwrap();
        }

        #[test]
        fn scope_path_error_codes_and_classes_per_variant() {
            let e = ScopePathError::HomeUnavailable;
            assert_eq!(e.code(), "gait.sandbox.home_unavailable");
            assert_eq!(e.class(), ErrorClass::Logical);
        }

        #[test]
        fn display_texts_unchanged() {
            // One variant only: the same text must survive both the direct
            // Display and the anyhow boundary that callers raise it through.
            let e = ScopePathError::HomeUnavailable;
            assert_eq!(e.to_string(), HOME_UNAVAILABLE_TEXT);
            let raised = coded_error::into_anyhow(ScopePathError::HomeUnavailable);
            assert_eq!(raised.to_string(), HOME_UNAVAILABLE_TEXT);
        }
    }
}

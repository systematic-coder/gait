#![allow(dead_code)] // planned feature: kernel write-enforcement sandbox; wired up in a future change

use std::path::{Path, PathBuf};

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

/// Exact paths denied within an otherwise-granted scope. Each path excludes
/// itself and everything beneath it. Applies to reads, metadata/stat, and unlink
/// on macOS, where a denied path is indistinguishable from a missing one. On
/// Linux (Landlock) reads and writes are denied, but `stat` is not controlled
/// and the ancestors of a denied path can only be listed, not otherwise
/// restricted. Does not affect execute (see spec Non-goals). A hard floor:
/// nothing in the unlock-grant flow can lift these — the hand always sources this
/// from its own local SandboxConfig, never from the wire (see build_scope_from_impulse).
///
/// The hand is the one owner of the deny rule: [`DenyPaths::covering`] answers
/// it for the file tools. The kernel layers
/// (`build_sbpl`, `landlock_plan`) take the same entries in resolved form via
/// [`DenyPaths::resolved`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DenyPaths {
    /// Paths to exclude, as configured and expanded, including everything beneath each.
    pub paths: Vec<PathBuf>,
}

/// What [`DenyPaths::covering`] matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenyHit<'a> {
    /// The target lies under this deny entry, as configured and expanded (not
    /// its resolved form).
    Path(&'a Path),
    /// The target itself cannot be resolved (relative, a link loop, an
    /// unreadable component), so it cannot be shown to be outside the deny.
    Unresolvable,
}

impl DenyHit<'_> {
    /// The rule text a denial names: the matched entry, or `unresolvable path`.
    pub fn rule(&self) -> String {
        match self {
            DenyHit::Path(p) => p.to_string_lossy().into_owned(),
            DenyHit::Unresolvable => "unresolvable path".to_owned(),
        }
    }
}

/// The kernel-facing form of one deny entry: where it really lands
/// ([`resolve_links`]), or, when that cannot be determined, the entry cleaned
/// as written. An entry is never dropped.
fn resolved_entry(entry: &Path) -> PathBuf {
    resolve_links(entry).unwrap_or_else(|| {
        if entry.is_absolute() {
            normalize_lexical(entry)
        } else {
            entry.to_path_buf()
        }
    })
}

impl DenyPaths {
    /// Each entry in its resolved form (see [`resolve_links`]), in order. An
    /// entry that cannot be resolved keeps its cleaned as-written path.
    pub fn resolved(&self) -> Vec<PathBuf> {
        self.paths.iter().map(|p| resolved_entry(p)).collect()
    }

    /// The deny entry that covers `target`, if any. A target is covered when
    /// where it resolves lies under where the entry resolves, as the kernel sees
    /// it: a symlink into a denied directory is denied through its real path, and
    /// a link inside a denied directory that points outside it is not covered
    /// (its real file is outside the deny). An
    /// entry is exempt for a target inside one of `allow_in_deny` when that
    /// allow path lies inside the entry (compared in resolved form on both
    /// sides, so a link that merely sits inside the allowed directory but points
    /// out of it is still denied). A target that cannot be resolved is
    /// [`DenyHit::Unresolvable`].
    pub fn covering<'a>(&'a self, target: &Path, allow_in_deny: &[PathBuf]) -> Option<DenyHit<'a>> {
        let Some(resolved) = resolve_links(target) else {
            return Some(DenyHit::Unresolvable);
        };
        for entry in &self.paths {
            let entry_resolved = resolved_entry(entry);
            if !resolved.starts_with(&entry_resolved) {
                continue;
            }
            let exempt = allow_in_deny.iter().any(|allow| {
                resolve_links(allow).is_some_and(|resolved_allow| {
                    resolved_allow.starts_with(&entry_resolved)
                        && resolved.starts_with(&resolved_allow)
                })
            });
            if !exempt {
                return Some(DenyHit::Path(entry.as_path()));
            }
        }
        None
    }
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
    /// Deny paths applied to the read scope — see [`DenyPaths`] doc comment.
    pub read_deny: DenyPaths,
    /// Deny paths applied to the write scope — see [`DenyPaths`] doc comment.
    pub write_deny: DenyPaths,
    /// Socket paths this process may not `connect()` to (unix sockets, the
    /// pathname sockets Landlock's `ResolveUnix` right covers on Linux).
    /// Same hard floor as read/write deny: sourced from the hand's own local
    /// config, never from the wire.
    pub connect_deny: DenyPaths,
    /// Paths that stay writable although a `write_deny` path contains them. Set only by the hand from its own layout, never from the wire.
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
            crate::landlock_apply::apply_with_probe(
                scope,
                crate::sandbox::sandbox_require(),
                &crate::landlock_apply::probe_abi,
            )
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
        LINUX_SYSTEM_READS
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        &[]
    }
}

/// The Linux system read roots (see [`platform_system_reads`]).
pub(crate) const LINUX_SYSTEM_READS: &[&str] = &[
    "/usr", "/lib", "/lib64", "/bin", "/sbin", "/etc", "/proc", "/dev",
];

/// The macOS read defaults the Seatbelt profile emits (see `sbpl::platform_read_defaults`).
/// The `@/` entry is a literal root, not a subpath. Empty off macOS.
#[cfg(target_os = "macos")]
pub(crate) const MACOS_READ_DEFAULTS: &[&str] = &[
    "@/", "/usr", "/System", "/Library", "/bin", "/sbin", "/private", "/var", "/etc", "/dev",
];

/// Off macOS no read defaults apply.
#[cfg(not(target_os = "macos"))]
pub(crate) const MACOS_READ_DEFAULTS: &[&str] = &[];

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

/// Whether the seal is required (`sandbox.require`). Set once by the hand (and
/// the brain, which always needs its seal) before `apply()`; the Landlock
/// applier reads it to decide fail-closed vs. best-effort when a requested
/// restriction (e.g. the connect deny below ABI 9) cannot be enforced.
static SANDBOX_REQUIRE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Record whether the seal is required. Call before `platform_sandbox().apply()`.
pub fn set_sandbox_require(require: bool) {
    SANDBOX_REQUIRE.store(require, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the seal is required (see [`set_sandbox_require`]).
pub fn sandbox_require() -> bool {
    SANDBOX_REQUIRE.load(std::sync::atomic::Ordering::Relaxed)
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
        read_deny: DenyPaths::default(),
        write_deny: DenyPaths::default(),
        connect_deny: DenyPaths::default(),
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
    use super::sbpl::sbpl_escape;
    use super::*;
    use std::path::PathBuf;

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
    fn a_link_inside_a_denied_dir_that_points_outside_is_not_covered() {
        let tmp = tempfile::TempDir::new().unwrap();
        let denied = tmp.path().join("denied");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&denied).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, denied.join("codebase")).unwrap();
        let deny = DenyPaths {
            paths: vec![denied.clone()],
        };

        // The kernel resolves the link first, so the real file is outside the deny.
        let through_link = denied.join("codebase/new_file.rs");
        assert_eq!(deny.covering(&through_link, &[]), None);
        // A file that really is under the deny stays covered.
        assert_eq!(
            deny.covering(&denied.join("gait.jsonc"), &[]),
            Some(DenyHit::Path(denied.as_path()))
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_link_outside_that_points_into_a_denied_dir_is_covered() {
        let tmp = tempfile::TempDir::new().unwrap();
        let denied = tmp.path().join("denied");
        std::fs::create_dir_all(&denied).unwrap();
        std::os::unix::fs::symlink(&denied, tmp.path().join("shortcut")).unwrap();
        let deny = DenyPaths {
            paths: vec![denied.clone()],
        };

        let hit = deny.covering(&tmp.path().join("shortcut/secret"), &[]);
        assert_eq!(hit, Some(DenyHit::Path(denied.as_path())));
    }

    #[cfg(unix)]
    #[test]
    fn a_denied_entry_that_is_itself_a_link_covers_its_real_directory() {
        let tmp = tempfile::TempDir::new().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        let entry = tmp.path().join("entry");
        std::os::unix::fs::symlink(&real, &entry).unwrap();
        let deny = DenyPaths {
            paths: vec![entry.clone()],
        };

        assert!(deny.covering(&real.join("k"), &[]).is_some());
        assert!(deny.covering(&entry.join("k"), &[]).is_some());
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
            read_deny: DenyPaths::default(),
            write_deny: DenyPaths::default(),
            connect_deny: DenyPaths::default(),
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
            read_deny: DenyPaths::default(),
            write_deny: DenyPaths::default(),
            connect_deny: DenyPaths::default(),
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
            read_deny: DenyPaths::default(),
            write_deny: DenyPaths::default(),
            connect_deny: DenyPaths::default(),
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
            read_deny: DenyPaths::default(),
            write_deny: DenyPaths::default(),
            connect_deny: DenyPaths::default(),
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
            read_deny: DenyPaths::default(),
            write_deny: DenyPaths::default(),
            connect_deny: DenyPaths::default(),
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
            read_deny: DenyPaths::default(),
            write_deny: DenyPaths::default(),
            connect_deny: DenyPaths::default(),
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
            read_deny: DenyPaths::default(),
            write_deny: DenyPaths::default(),
            connect_deny: DenyPaths::default(),
            write_allow_in_deny: Vec::new(),
        };
        let p = build_sbpl(&scope);
        assert!(
            !p.contains("network-bind"),
            "local_bind=false must not emit network-bind even under full network policy: {p}"
        );
    }

    #[test]
    fn deny_paths_are_emitted_after_the_allows() {
        let scope = SandboxScope {
            read_all: true,
            readable: vec![],
            writable: vec![PathBuf::from("/repo")],
            network: NetworkPolicy::Deny,
            local_bind: false,
            read_deny: DenyPaths {
                paths: vec![PathBuf::from("/secret/id")],
            },
            write_deny: DenyPaths {
                paths: vec![PathBuf::from("/repo/.git")],
            },
            connect_deny: DenyPaths::default(),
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

    #[cfg(unix)]
    #[test]
    fn a_deny_under_a_symlinked_prefix_matches_the_path_the_kernel_sees() {
        // A missing deny path under a symlinked directory: the profile must name
        // the real directory, because the kernel sees the resolved path.
        let tmp = tempfile::TempDir::new().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, tmp.path().join("link")).unwrap();
        let scope = SandboxScope {
            read_all: true,
            read_deny: DenyPaths {
                paths: vec![tmp.path().join("link/missing")],
            },
            ..Default::default()
        };
        let p = build_sbpl(&scope);
        let kernel_path = canonical(&real).join("missing");
        let expected = format!(
            r#"(deny file-read* file-write* (subpath "{}"))"#,
            kernel_path.display()
        );
        assert!(p.contains(&expected), "{p}");
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_deny_path_is_resolved_through_a_symlinked_ancestor() {
        let tmp = tempfile::TempDir::new().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, tmp.path().join("link")).unwrap();
        let deny = DenyPaths {
            paths: vec![tmp.path().join("link/missing/deeper")],
        };
        assert_eq!(
            deny.resolved(),
            vec![canonical(&real).join("missing/deeper")]
        );
    }

    #[test]
    fn the_profile_emits_an_allow_inside_a_deny_after_the_deny() {
        let scope = SandboxScope {
            writable: vec![PathBuf::from("/repo")],
            write_deny: DenyPaths {
                paths: vec![PathBuf::from("/repo/gait")],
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
            read_deny: DenyPaths {
                paths: vec![secret.clone()],
            },
            write_deny: DenyPaths::default(),
            connect_deny: DenyPaths::default(),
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
            read_deny: DenyPaths::default(),
            write_deny: DenyPaths::default(),
            connect_deny: DenyPaths::default(),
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
    fn parents_of_a_denied_path_cannot_be_moved() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = canonical(tmp.path());
        let existing_parent = root.join("gh");
        std::fs::create_dir_all(&existing_parent).unwrap();
        let gait_dir = existing_parent.join("gd");
        let missing_parent = root.join("gh2");
        let denied_missing = missing_parent.join("sub/denied");
        let outside = PathBuf::from("/outside-root/parent/denied");
        let scope = SandboxScope {
            read_all: true,
            writable: vec![root.clone()],
            write_deny: DenyPaths {
                paths: vec![gait_dir.clone(), denied_missing.clone(), outside.clone()],
            },
            write_allow_in_deny: vec![gait_dir.join("outputs")],
            read_deny: DenyPaths {
                paths: vec![gait_dir.clone()],
            },
            ..Default::default()
        };
        let p = build_sbpl(&scope);
        let allow = p.find("(allow file-write* file-read* (subpath \"").unwrap();
        let existing_line = format!(
            "(deny file-write-unlink (literal \"{}\"))",
            sbpl_escape(&existing_parent)
        );
        let missing_line = format!(
            "(deny file-write* (literal \"{}\"))",
            sbpl_escape(&missing_parent)
        );
        let existing_at = p.find(&existing_line).expect(&p);
        let missing_at = p.find(&missing_line).expect(&p);
        assert!(existing_at > allow && missing_at > allow, "{p}");
        assert_eq!(p.matches(&existing_line).count(), 1, "{p}");
        assert_eq!(p.matches(&missing_line).count(), 1, "{p}");
        let outside_parent = format!("(literal \"{}\")", sbpl_escape(outside.parent().unwrap()));
        assert!(!p.contains(&outside_parent), "{p}");
        let root_parent_line = format!("(literal \"{}\")", sbpl_escape(root.parent().unwrap()));
        assert!(!p.contains(&root_parent_line), "{p}");
    }

    #[test]
    fn parents_of_a_denied_path_resolve_links_forms() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = canonical(tmp.path());
        let real_parent = root.join("real");
        std::fs::create_dir_all(&real_parent).unwrap();
        let link_parent = root.join("link");
        std::os::unix::fs::symlink(&real_parent, &link_parent).unwrap();
        let gait_dir = link_parent.join("gd");
        let scope = SandboxScope {
            read_all: true,
            writable: vec![link_parent.clone()],
            read_deny: DenyPaths {
                paths: vec![gait_dir.clone()],
            },
            ..Default::default()
        };
        let p = build_sbpl(&scope);
        let real_line = format!(
            "(deny file-write-unlink (literal \"{}\"))",
            sbpl_escape(&real_parent)
        );
        assert!(p.contains(&real_line), "{p}");
        assert_eq!(p.matches(&real_line).count(), 1, "{p}");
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
            read_deny: DenyPaths::default(),
            write_deny: DenyPaths::default(),
            connect_deny: DenyPaths::default(),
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
    fn hook_access_follows_the_hooks_section() {
        use gait_types::config::{SandboxConfig, ToolAccessOverride};
        use gait_types::types::ToolAccess;

        let default_access = ToolAccess {
            reads: true,
            writes: true,
            spawns: true,
            ..Default::default()
        };
        let access = super::ceiling::hook_access(&SandboxConfig::default());
        assert_eq!(access, default_access);

        let mut cfg = SandboxConfig::default();
        cfg.hooks.access = ToolAccessOverride {
            network: Some(true),
            writes: Some(false),
            ..Default::default()
        };
        let access = super::ceiling::hook_access(&cfg);
        assert!(access.network);
        assert!(!access.writes);
        assert!(access.reads);
        assert!(access.spawns);

        // The `tools` map is not consulted for hooks.
        let mut cfg = SandboxConfig::default();
        cfg.tools.insert(
            "shell".to_string(),
            ToolAccessOverride {
                reads: Some(false),
                writes: Some(false),
                network: Some(true),
                local_bind: Some(true),
            },
        );
        let access = super::ceiling::hook_access(&cfg);
        assert_eq!(access, default_access);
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
        let d = DenyPaths::default();
        assert!(d.paths.is_empty());
    }

    #[test]
    fn sandbox_scope_default_has_empty_deny() {
        let s = SandboxScope::default();
        assert!(s.read_deny.paths.is_empty());
        assert!(s.write_deny.paths.is_empty());
    }

    #[test]
    fn deny_paths_with_home_expands_tilde_and_codebase() {
        let patterns = vec![
            "~/.ssh".to_string(),
            "$CODEBASE/secret".to_string(),
            "/abs/x".to_string(),
        ];
        let split = super::ceiling::deny_paths_with_home(
            &patterns,
            Some(std::path::Path::new("/h")),
            std::path::Path::new("/c"),
        )
        .unwrap();
        assert_eq!(
            split.paths,
            vec![
                std::path::PathBuf::from("/h/.ssh"),
                std::path::PathBuf::from("/c/secret"),
                std::path::PathBuf::from("/abs/x"),
            ]
        );
    }

    #[test]
    fn deny_paths_with_home_none_rejects_tilde_entry() {
        let patterns = vec![
            "/abs/x".to_string(),
            "~/.ssh/**".to_string(),
            "$CODEBASE/s".to_string(),
        ];
        let err = super::ceiling::deny_paths_with_home(&patterns, None, std::path::Path::new("/c"))
            .unwrap_err();
        assert_eq!(err.entry, "~/.ssh/**");
    }

    #[test]
    fn deny_paths_with_home_none_keeps_non_tilde_entries() {
        let patterns = vec![
            "/abs/x".to_string(),
            "$CODEBASE/s".to_string(),
            "**/*.pem".to_string(),
        ];
        // The entries are taken literally: a wildcard entry is kept as written
        // (config refuses it before it gets here).
        let split =
            super::ceiling::deny_paths_with_home(&patterns, None, std::path::Path::new("/c"))
                .unwrap();
        assert_eq!(
            split.paths,
            vec![
                std::path::PathBuf::from("/abs/x"),
                std::path::PathBuf::from("/c/s"),
                std::path::PathBuf::from("**/*.pem"),
            ]
        );
    }

    #[test]
    fn deny_paths_with_home_none_rejects_bare_tilde_and_tilde_glob() {
        let err = super::ceiling::deny_paths_with_home(
            &["~".to_string()],
            None,
            std::path::Path::new("/c"),
        )
        .unwrap_err();
        assert_eq!(err.entry, "~");

        let err = super::ceiling::deny_paths_with_home(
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

    use super::{normalize_lexical, resolve_links};
    use super::{NetworkPolicy, SandboxScope};
    use std::fmt::Write;
    use std::path::Path;
    use std::path::PathBuf;

    /// The resolved paths `build_sbpl` emits for the scope's grants: the
    /// readable roots, the writable roots, and the write allows that lie inside
    /// a write deny. Each is passed through [`super::resolve_links`], keeping the
    /// as-written path when it cannot be resolved.
    pub(crate) fn file_grants(scope: &SandboxScope) -> (Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>) {
        let resolve = |ps: &[PathBuf]| -> Vec<PathBuf> {
            ps.iter()
                .map(|p| super::resolve_links(p).unwrap_or_else(|| p.to_path_buf()))
                .collect()
        };
        let reads = resolve(&scope.readable);
        let writes = resolve(&scope.writable);
        let allows = resolve(&scope.write_allow_in_deny);
        let within = super::write_allows_within_denies(&writes, &allows);
        (reads, writes, within)
    }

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
        super::MACOS_READ_DEFAULTS
    }

    #[cfg(not(target_os = "macos"))]
    fn platform_read_defaults() -> &'static [&'static str] {
        &[]
    }

    /// Escape a path string for embedding in an SBPL double-quoted literal.
    /// Escapes backslash and double-quote (the only SBPL-significant chars in a path).
    pub(crate) fn sbpl_escape(path: &std::path::Path) -> String {
        sbpl_escape_str(&path.to_string_lossy())
    }

    /// Escape a string for embedding in an SBPL double-quoted literal.
    /// Escapes backslash and double-quote (the only SBPL-significant chars in a path).
    pub(crate) fn sbpl_escape_str(s: &str) -> String {
        s.replace('\\', "\\\\").replace('"', "\\\"")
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
        let (reads, writes, allows_in_deny) = file_grants(scope);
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
            // Explicit scope paths, resolved through the one resolver
            // ([`file_grants`]) so the kernel sees the real path.
            for c in &reads {
                writeln!(s, r#"(allow file-read* (subpath "{}"))"#, sbpl_escape(c)).unwrap();
            }
            // Broad stat/readdir — needed by many tools even when read content is restricted.
            writeln!(s, "(allow file-read-metadata)").unwrap();
        }

        // Writes (and reads under writable, so tools can read what they write).
        // Resolve writable paths so symlinks in the path (e.g. /var → /private/var
        // on macOS) are resolved to the kernel-visible path before embedding in the profile.
        for c in &writes {
            writeln!(
                s,
                r#"(allow file-write* file-read* (subpath "{}"))"#,
                sbpl_escape(c)
            )
            .unwrap();
        }

        // Deny paths win over every allow above (Seatbelt: the last matching
        // rule decides), so they are emitted after the read and write allows.
        // Each is the entry's resolved form, the path the kernel sees.
        for p in scope.read_deny.resolved() {
            writeln!(
                s,
                r#"(deny file-read* file-write* (subpath "{}"))"#,
                sbpl_escape(&p)
            )
            .unwrap();
        }
        for p in scope.write_deny.resolved() {
            writeln!(s, r#"(deny file-write* (subpath "{}"))"#, sbpl_escape(&p)).unwrap();
        }

        // Allows inside a write deny come after every deny (last match wins).
        for p in &allows_in_deny {
            writeln!(
                s,
                r#"(allow file-write* file-read* (subpath "{}"))"#,
                sbpl_escape(p)
            )
            .unwrap();
        }

        // Parents of a denied path: a sealed process could otherwise rename a
        // parent directory away and move its own directory into the place of the
        // denied one. Under a writable root, an existing parent may not be
        // unlinked or renamed; a missing one may not be created.
        let mut parents_emitted: Vec<PathBuf> = Vec::new();
        for entry in scope
            .read_deny
            .paths
            .iter()
            .chain(scope.write_deny.paths.iter())
        {
            let mut forms = vec![entry.clone()];
            if entry.is_absolute() {
                forms[0] = normalize_lexical(entry);
            }
            if let Some(r) = resolve_links(entry) {
                forms.push(r);
            }
            for form in forms {
                for parent in form.ancestors().skip(1) {
                    if parent == Path::new("/") || !parent.is_absolute() {
                        continue;
                    }
                    let under_writable = scope.writable.iter().any(|w| {
                        let w_resolved = resolve_links(w).unwrap_or_else(|| normalize_lexical(w));
                        parent.starts_with(w) || parent.starts_with(&w_resolved)
                    });
                    if !under_writable || parents_emitted.iter().any(|q| q == parent) {
                        continue;
                    }
                    parents_emitted.push(parent.to_path_buf());
                    if parent.exists() {
                        writeln!(
                            s,
                            r#"(deny file-write-unlink (literal "{}"))"#,
                            sbpl_escape(parent)
                        )
                        .unwrap();
                    } else {
                        writeln!(
                            s,
                            r#"(deny file-write* (literal "{}"))"#,
                            sbpl_escape(parent)
                        )
                        .unwrap();
                    }
                }
            }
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

    use super::{DenyPaths, NetworkPolicy, SandboxScope};
    use gait_platform::{NativePlatform, Platform};
    use gait_types::config::{NetworkConfig, SandboxConfig, ToolAccessOverride};
    use gait_types::types::ToolAccess;
    use std::path::{Path, PathBuf};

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

    /// The deny entries from config, as paths: each is taken literally (config
    /// refuses wildcard and relative entries). Public so hand.rs can call it
    /// when loading its local SandboxConfig.
    pub fn deny_paths(patterns: &[String]) -> DenyPaths {
        DenyPaths {
            paths: patterns.iter().map(PathBuf::from).collect(),
        }
    }

    /// [`deny_paths`] after expanding each entry through the same
    /// `expand_path_vars` used for the sandbox's readable/writable entries
    /// (`~/` -> home, `$CODEBASE` -> codebase). One expansion door for all
    /// path config; no second expander.
    ///
    /// With `Some(home)` the behaviour is exactly as before. With `None` the
    /// `$CODEBASE` expansion still happens, but a `~` entry (one that
    /// `expand_path_vars` would expand with the home) cannot be resolved, so
    /// the call is an error ([`DenyHomeUnresolved`] naming the first such
    /// entry) — fail closed instead of silently narrowing the policy.
    pub fn deny_paths_with_home(
        patterns: &[String],
        home: Option<&Path>,
        codebase: &Path,
    ) -> Result<DenyPaths, DenyHomeUnresolved> {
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
        Ok(deny_paths(&expanded))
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
        access: ToolAccess,
        narrow_only: bool,
    ) -> ToolAccess {
        if let Some(o) = cfg.tools.get(tool_name) {
            return apply_override(o, access, narrow_only);
        }
        access
    }

    /// Apply the four `Option<bool>` override fields of `o` (`reads`, `writes`,
    /// `network`, `local_bind`; `spawns` has no override and is always
    /// preserved) on top of `access`. In replace mode (`narrow_only == false`),
    /// each `Some(v)` sets the field to `v`. In narrow-only mode
    /// (`narrow_only == true`), only `Some(false)` clears a field; `Some(true)`
    /// and `None` leave it unchanged, so a tool can never be widened.
    fn apply_override(
        o: &ToolAccessOverride,
        mut access: ToolAccess,
        narrow_only: bool,
    ) -> ToolAccess {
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
        access
    }

    /// The `ToolAccess` hooks run with: reads, writes and spawns, no network,
    /// then the `sandbox.hooks` access overrides applied in replace mode. The
    /// `sandbox.tools` map is not consulted — only this section scopes hooks.
    pub fn hook_access(cfg: &SandboxConfig) -> ToolAccess {
        let access = ToolAccess {
            reads: true,
            writes: true,
            spawns: true,
            ..Default::default()
        };
        apply_override(&cfg.hooks.access, access, false)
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
            read_deny: DenyPaths::default(),
            write_deny: DenyPaths::default(),
            connect_deny: DenyPaths::default(),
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

//! Linux applier: probes the Landlock ABI, builds the ruleset from the
//! planner's rules and restricts the calling thread (and the children it
//! creates afterwards). Irreversible; never call it in a shared test process.

use crate::sandbox::{SandboxScope, SandboxStatus};

/// The kernel's Landlock ABI version, or the errno that probing failed with.
pub(crate) type AbiProbe = dyn Fn() -> Result<i32, i32>;

/// Probe the running kernel via `landlock_create_ruleset(NULL, 0, VERSION)`.
pub(crate) fn probe_abi() -> Result<i32, i32> {
    // SAFETY: a pure query; null attr and zero size with the VERSION flag.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            1u32,
        )
    };
    if rc < 0 {
        Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::ENOSYS))
    } else {
        Ok(rc as i32)
    }
}

/// Newest ABI the landlock 0.4.7 crate knows. ABI < 3 is Unavailable.
const MAX_ABI: i32 = 9;

/// An errno shown by name when it is one of the expected ones.
#[derive(Debug, Clone, Copy)]
struct Errno(i32);

impl std::fmt::Display for Errno {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            libc::ENOSYS => f.write_str("ENOSYS"),
            libc::EOPNOTSUPP => f.write_str("EOPNOTSUPP"),
            libc::EPERM => f.write_str("EPERM"),
            other => write!(f, "errno {other}"),
        }
    }
}

/// Why the seal could not be applied. Its `Display` is the `Unavailable` reason.
#[derive(Debug, thiserror::Error)]
enum SealError {
    #[error(
        "Landlock unavailable: landlock_create_ruleset failed with {0} (kernel without Landlock, \
         or the syscall is blocked)"
    )]
    Probe(Errno),
    #[error(
        "Landlock ABI {0} is too old (need 3 or newer, else truncate and refer rights would be silently dropped)"
    )]
    AbiTooOld(i32),
    #[error("Landlock ruleset creation failed (ABI {abi}): {source}")]
    Create {
        abi: i32,
        source: landlock::RulesetError,
    },
    #[error("Landlock rule for {} failed: {source}", path.display())]
    PathRule {
        path: std::path::PathBuf,
        source: landlock::RulesetError,
    },
    #[error("Landlock network rule for port {port} failed: {source}")]
    NetRule {
        port: u16,
        source: landlock::RulesetError,
    },
    #[error("Landlock not applied: no_new_privs failed with {0}")]
    NoNewPrivs(Errno),
    #[error("Landlock not enforced by the kernel (ABI {0})")]
    NotEnforced(i32),
    #[error("Landlock restrict_self failed (ABI {abi}): {source}")]
    Restrict {
        abi: i32,
        source: landlock::RulesetError,
    },
    #[error("connect deny not enforced: Landlock ABI {0}, needs 9")]
    ConnectDenyUnsupported(i32),
}

/// Limits of the applied enforcement, for the status reason. Pure.
pub(crate) fn status_notes(
    network: &crate::sandbox::NetworkPolicy,
    net: &crate::landlock_plan::NetPlan,
    connect: &[crate::landlock_plan::PathRule],
    found: i32,
) -> Vec<String> {
    use crate::sandbox::NetworkPolicy;
    let mut notes = Vec::new();
    let wants_net = net.handle_connect || net.handle_bind;
    if found < 4 {
        if wants_net {
            notes.push(format!(
                "network not enforced (Landlock ABI {found} lacks TCP rules; needs 4)"
            ));
        }
    } else {
        if let NetworkPolicy::Hosts(_) = network {
            let ports: Vec<String> = net.connect_ports.iter().map(u16::to_string).collect();
            notes.push(format!(
                "network Hosts: host filtering is not enforced, TCP connect allowed to ports {} on any host",
                ports.join(", ")
            ));
        }
        if net.handle_connect {
            notes.push("UDP (including DNS) is not covered by Landlock".into());
        }
    }
    if found > MAX_ABI {
        notes.push(format!(
            "Landlock ABI {found} is newer than the newest ABI this build knows ({MAX_ABI}): rights added after it are not restricted"
        ));
    }
    if found < 5 {
        notes.push(format!(
            "device ioctl restriction not enforced (Landlock ABI {found} lacks IoctlDev; needs 5)"
        ));
    }
    if found < 6 {
        notes.push(format!(
            "signal scoping not enforced (Landlock ABI {found}; needs 6)"
        ));
        notes.push(format!(
            "abstract unix socket scoping not enforced (Landlock ABI {found}; needs 6)"
        ));
    }
    if connect.is_empty() {
        if found >= 9 {
            notes.push(
                "pathname unix socket connect (ResolveUnix) not restricted (not handled by this build)"
                    .into(),
            );
        }
    } else if found >= 9 {
        notes.push(format!(
            "unix socket connect (ResolveUnix) restricted for {} listed paths",
            connect.len()
        ));
    } else {
        notes.push(format!(
            "connect deny not enforced: Landlock ABI {found}, needs 9"
        ));
    }
    notes
}

fn unavailable(why: SealError) -> anyhow::Result<SandboxStatus> {
    Ok(SandboxStatus::Unavailable {
        reason: why.to_string(),
    })
}

/// The fs rights this build actually handles: `Execute` stays unhandled (deny
/// does not affect execute). `ResolveUnix` is handled only on ABI >= 9 when
/// the scope denies pathname-socket connect: then the deny-list carve on `/`
/// keeps every socket not listed connectable. Without a connect deny,
/// `ResolveUnix` stays unhandled so a sealed process can still reach pathname
/// unix sockets like /run/nscd.
fn handled_fs(abi: landlock::ABI, with_connect: bool) -> landlock::BitFlags<landlock::AccessFs> {
    use landlock::{Access, AccessFs};
    let mut handled = AccessFs::from_all(abi) & !AccessFs::Execute;
    if !with_connect {
        handled &= !AccessFs::ResolveUnix;
    }
    handled
}

/// The access mask a planned rule is added with. Pure: the tests assert on it
/// directly, and the applier uses it for every rule it adds.
///
/// For a non-directory the mask is further masked to file rights (a directory
/// right on a file fails with EINVAL); for a Connect file rule that keeps
/// `ResolveUnix` (landlock-0.4.x fs.rs), so a sibling socket in the same
/// carved directory keeps its own connect right.
fn rule_mask(
    rights: crate::landlock_plan::Rights,
    abi: landlock::ABI,
    handled: landlock::BitFlags<landlock::AccessFs>,
    read_rights: landlock::BitFlags<landlock::AccessFs>,
    is_dir: bool,
) -> landlock::BitFlags<landlock::AccessFs> {
    use landlock::{Access, AccessFs};
    let mut access = match rights {
        crate::landlock_plan::Rights::Read => read_rights,
        // A granted tree must not re-grant a socket the connect deny carved
        // away: `ResolveUnix` stays out of the read/write masks.
        crate::landlock_plan::Rights::ReadWrite => handled & !AccessFs::ResolveUnix,
        // List-only for a carved directory: ReadDir only.
        crate::landlock_plan::Rights::List => landlock::BitFlags::from(AccessFs::ReadDir),
        // Connect-only grant: `ResolveUnix` on a pathname, no file read/write.
        crate::landlock_plan::Rights::Connect => landlock::BitFlags::from(AccessFs::ResolveUnix),
    };
    if !is_dir {
        access &= AccessFs::from_file(abi);
    }
    access
}

/// Apply `scope` to the calling thread using `probe` for the ABI.
///
/// Returns `Unavailable` (never an error, never a half-applied ruleset) when
/// the kernel lacks Landlock or the syscalls are blocked. Also confines every
/// child the calling thread creates afterwards; threads that already exist
/// stay unconfined, so callers seal before starting any other thread.
pub(crate) fn apply_with_probe(
    scope: &SandboxScope,
    require: bool,
    probe: &AbiProbe,
) -> anyhow::Result<SandboxStatus> {
    use landlock::{
        AccessFs, AccessNet, Compatible, NetPort, PathBeneath, PathFd, Ruleset, RulesetAttr,
        RulesetCreatedAttr, ABI,
    };

    let found = match probe() {
        Ok(v) => v,
        Err(errno) => return unavailable(SealError::Probe(Errno(errno))),
    };
    if found < 3 {
        return unavailable(SealError::AbiTooOld(found));
    }

    let mut eff = scope.clone();
    if !eff.read_all {
        eff.readable.extend(
            crate::sandbox::platform_system_reads()
                .iter()
                .map(std::path::PathBuf::from),
        );
    }
    eff.writable.push("/dev/null".into());
    eff.writable.push("/dev/tty".into());
    let plan = crate::landlock_plan::plan(&eff);

    // ResolveUnix is handled only when the plan carries a connect carve and
    // the ABI supports it; the carve keeps non-denied sockets connectable.
    // Below ABI 9 the deny cannot be enforced at all: with `sandbox.require`
    // the seal fails closed (the caller then rejects the tool call); without
    // it the seal is still applied — filesystem and network keep their cover
    // and the status notes name the dropped connect deny.
    let with_connect = !plan.connect.is_empty() && found >= 9;
    if !plan.connect.is_empty() && found < 9 && require {
        return unavailable(SealError::ConnectDenyUnsupported(found));
    }
    let abi = ABI::from(found.min(MAX_ABI));
    let handled = handled_fs(abi, with_connect);
    let read_rights = AccessFs::from_read(abi) & !AccessFs::Execute;

    let mut net_handled = landlock::BitFlags::<AccessNet>::empty();
    if found >= 4 {
        if plan.net.handle_connect {
            net_handled |= AccessNet::ConnectTcp;
        }
        if plan.net.handle_bind {
            net_handled |= AccessNet::BindTcp;
        }
    }
    let mut built = Ruleset::default()
        .set_compatibility(landlock::CompatLevel::BestEffort)
        .handle_access(handled);
    // `handle_access` rejects an empty set ("empty access-right"), so the
    // network rights are handled only when the plan restricts some. A scope
    // that allows all network and binds (the shell with `network` and
    // `local_bind`) handles none, and must still seal the filesystem.
    if !net_handled.is_empty() {
        built = built.and_then(|r| r.handle_access(net_handled));
    }
    if found >= 6 {
        built = built
            .and_then(|r| r.scope(landlock::Scope::AbstractUnixSocket | landlock::Scope::Signal));
    }
    let created = built.and_then(|r| r.create());
    let mut ruleset = match created {
        Ok(r) => r,
        Err(source) => return unavailable(SealError::Create { abi: found, source }),
    };
    for rule in plan.read.iter().chain(plan.write.iter()) {
        let access = rule_mask(rule.rights, abi, handled, read_rights, rule.is_dir);
        // A path that vanished since planning is simply not granted.
        let Ok(fd) = PathFd::new(&rule.path) else {
            continue;
        };
        ruleset = match ruleset.add_rule(PathBeneath::new(fd, access)) {
            Ok(r) => r,
            Err(source) => {
                return unavailable(SealError::PathRule {
                    path: rule.path.clone(),
                    source,
                })
            }
        };
    }

    if with_connect {
        for rule in &plan.connect {
            let access = rule_mask(rule.rights, abi, handled, read_rights, rule.is_dir);
            // A path that vanished since planning is simply not granted.
            let Ok(fd) = PathFd::new(&rule.path) else {
                continue;
            };
            ruleset = match ruleset.add_rule(PathBeneath::new(fd, access)) {
                Ok(r) => r,
                Err(source) => {
                    return unavailable(SealError::PathRule {
                        path: rule.path.clone(),
                        source,
                    })
                }
            };
        }
    }

    if net_handled.contains(AccessNet::ConnectTcp) {
        for port in &plan.net.connect_ports {
            ruleset = match ruleset.add_rule(NetPort::new(*port, AccessNet::ConnectTcp)) {
                Ok(r) => r,
                Err(source) => {
                    return unavailable(SealError::NetRule {
                        port: *port,
                        source,
                    })
                }
            };
        }
    }

    // SAFETY: plain prctl with constant arguments.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        return unavailable(SealError::NoNewPrivs(Errno(errno)));
    }
    // From here no_new_privs stays set even if restrict_self fails: harmless (it
    // only stops later privilege gain) and the status is still `Unavailable`.
    match ruleset.restrict_self() {
        Ok(status) if status.ruleset == landlock::RulesetStatus::NotEnforced => {
            unavailable(SealError::NotEnforced(found))
        }
        Ok(_) => {
            let notes = status_notes(&scope.network, &plan.net, &plan.connect, found);
            Ok(if notes.is_empty() {
                SandboxStatus::Active
            } else {
                SandboxStatus::ActiveWithNotes { notes }
            })
        }
        Err(source) => unavailable(SealError::Restrict { abi: found, source }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;

    fn reason(s: SandboxStatus) -> String {
        match s {
            SandboxStatus::Unavailable { reason } => reason,
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    #[test]
    fn unavailable_reason_names_the_errno() {
        let scope = SandboxScope::default();
        for (errno, name) in [
            (libc::ENOSYS, "ENOSYS"),
            (libc::EOPNOTSUPP, "EOPNOTSUPP"),
            (libc::EPERM, "EPERM"),
        ] {
            let r = reason(apply_with_probe(&scope, true, &move || Err(errno)).unwrap());
            assert!(r.contains(name), "reason {r:?} must name {name}");
        }
        let r = reason(apply_with_probe(&scope, true, &|| Err(99)).unwrap());
        assert!(r.contains("99"), "unknown errno is still named: {r:?}");
    }

    fn net(c: bool, b: bool, ports: &[u16]) -> crate::landlock_plan::NetPlan {
        crate::landlock_plan::NetPlan {
            handle_connect: c,
            handle_bind: b,
            connect_ports: ports.to_vec(),
        }
    }

    fn joined(v: Vec<String>) -> String {
        v.join(" | ")
    }

    #[test]
    fn below_abi_four_says_network_not_enforced() {
        use crate::sandbox::NetworkPolicy::*;
        let n = joined(status_notes(&Deny, &net(true, true, &[]), &[], 3));
        assert!(n.contains("network not enforced"), "{n}");
        // Nothing to enforce under All with local_bind: no network note.
        let n = joined(status_notes(&All, &net(false, false, &[]), &[], 3));
        assert!(!n.contains("network not enforced"), "{n}");
    }

    #[test]
    fn hosts_says_host_filtering_and_udp_are_not_enforced() {
        let n = joined(status_notes(
            &crate::sandbox::NetworkPolicy::Hosts(vec!["example.com".into()]),
            &net(true, true, &[80, 443]),
            &[],
            4,
        ));
        assert!(n.contains("host filtering is not enforced"), "{n}");
        assert!(n.contains("UDP"), "{n}");
        assert!(n.contains("80") && n.contains("443"), "{n}");
    }

    #[test]
    fn deny_mentions_udp_and_a_fully_covered_scope_has_no_notes() {
        use crate::sandbox::NetworkPolicy::*;
        let n = joined(status_notes(&Deny, &net(true, true, &[]), &[], 4));
        assert!(n.contains("UDP"), "{n}");
        assert!(!n.contains("network not enforced"), "{n}");
        assert!(status_notes(&All, &net(false, false, &[]), &[], 6).is_empty());
        let n = joined(status_notes(&All, &net(false, false, &[]), &[], MAX_ABI));
        assert!(n.contains("ResolveUnix"), "{n}");
        assert!(!n.contains("ioctl"), "{n}");
        assert!(!n.contains("signal"), "{n}");
        assert!(!n.contains("abstract unix socket"), "{n}");
        let n = joined(status_notes(&All, &net(false, false, &[]), &[], 4));
        assert!(!n.is_empty(), "{n}");
        assert!(n.contains("not enforced"), "{n}");
    }

    #[test]
    fn abi_newer_than_handled_names_the_unhandled_rights() {
        use crate::sandbox::NetworkPolicy::*;
        let n = joined(status_notes(
            &All,
            &net(false, false, &[]),
            &[],
            MAX_ABI + 2,
        ));
        assert!(n.contains(&format!("ABI {}", MAX_ABI + 2)), "{n}");
        assert!(n.contains("not restricted"), "{n}");
    }

    #[test]
    fn older_kernel_notes_name_the_unenforced_scoping() {
        use crate::sandbox::NetworkPolicy::*;
        // ABI 4: none of the newer scoping is handled yet.
        let n = joined(status_notes(&All, &net(false, false, &[]), &[], 4));
        assert!(n.contains("ioctl"), "{n}");
        assert!(n.contains("signal"), "{n}");
        assert!(n.contains("abstract unix socket"), "{n}");
        assert!(n.contains("not enforced"), "{n}");
        // ABI 5: ioctl on devices is handled, the ABI-6 scoping is not.
        let n = joined(status_notes(&All, &net(false, false, &[]), &[], 5));
        assert!(n.contains("signal"), "{n}");
        assert!(n.contains("abstract unix socket"), "{n}");
        assert!(!n.contains("ioctl"), "{n}");
        assert!(n.contains("not enforced"), "{n}");
        // ABI 6: everything handled, nothing to note.
        let n = joined(status_notes(&All, &net(false, false, &[]), &[], 6));
        assert!(!n.contains("ioctl"), "{n}");
        assert!(!n.contains("signal"), "{n}");
        assert!(!n.contains("abstract unix socket"), "{n}");
        assert!(n.is_empty(), "expected no notes at ABI 6: {n}");
        // ABI 9 (= MAX_ABI): the only note is the unhandled ResolveUnix.
        let n = joined(status_notes(&All, &net(false, false, &[]), &[], 9));
        assert!(n.contains("ResolveUnix"), "{n}");
        assert!(!n.contains("ioctl"), "{n}");
        assert!(!n.contains("signal"), "{n}");
        assert!(!n.contains("abstract unix socket"), "{n}");
        // Newer than the crate knows: named as newer.
        let n = joined(status_notes(&All, &net(false, false, &[]), &[], 10));
        assert!(n.contains("newer"), "{n}");
        assert!(n.contains("ABI 10"), "{n}");
    }

    #[test]
    fn resolve_unix_stays_unhandled_without_a_connect_deny() {
        let handled = handled_fs(landlock::ABI::V9, false);
        assert!(
            !handled.contains(landlock::AccessFs::ResolveUnix),
            "ResolveUnix must not be handled: {handled:?}"
        );
    }

    #[test]
    fn resolve_unix_is_handled_when_a_connect_deny_exists() {
        let handled = handled_fs(landlock::ABI::V9, true);
        assert!(
            handled.contains(landlock::AccessFs::ResolveUnix),
            "ResolveUnix must be handled with a connect deny: {handled:?}"
        );
        // Lower ABIs cannot handle it at all.
        assert!(!handled_fs(landlock::ABI::V8, true).contains(landlock::AccessFs::ResolveUnix));
    }

    #[test]
    fn a_writable_tree_does_not_regrant_a_denied_socket() {
        // A scope with a writable tree under a connect deny: the write rule
        // masks `ResolveUnix` out (the WriteRight match arm), so a granted
        // tree never re-grants a socket the deny carved away.
        let tmp = tempfile::tempdir().unwrap();
        let sockets = tmp.path().join("sockets");
        std::fs::create_dir_all(&sockets).unwrap();
        let scope = SandboxScope {
            read_all: true,
            writable: vec![tmp.path().join("w")],
            connect_deny: crate::sandbox::DenyPaths {
                paths: vec![sockets.join("agent.sock")],
            },
            ..Default::default()
        };
        let plan = crate::landlock_plan::plan(&scope);
        assert!(!plan.connect.is_empty(), "the connect deny must carve");
        // The behaviour under test is the mask the applier builds for the
        // write rules: `handled & !ResolveUnix` for ReadWrite, so a granted
        // tree never re-grants a socket the deny carved away. Assert on the
        // pure mask function the applier uses for every rule it adds.
        let abi = landlock::ABI::V9;
        let handled = handled_fs(abi, true);
        let read_rights = landlock::AccessFs::from_read(abi) & !landlock::AccessFs::Execute;
        let write_mask = rule_mask(
            crate::landlock_plan::Rights::ReadWrite,
            abi,
            handled,
            read_rights,
            true,
        );
        assert!(
            !write_mask.contains(landlock::AccessFs::ResolveUnix),
            "a ReadWrite rule must not carry ResolveUnix: {write_mask:?}"
        );
        let list_mask = rule_mask(
            crate::landlock_plan::Rights::List,
            abi,
            handled,
            read_rights,
            true,
        );
        assert_eq!(
            list_mask,
            landlock::BitFlags::from(landlock::AccessFs::ReadDir),
            "a List rule carries ReadDir only"
        );
        let denied = sockets.join("agent.sock");
        for rule in plan.write.iter().chain(plan.read.iter()) {
            if denied.starts_with(&rule.path) {
                let mask = rule_mask(rule.rights, abi, handled, read_rights, rule.is_dir);
                assert!(
                    !mask.contains(landlock::AccessFs::ResolveUnix),
                    "rule {rule:?} on the denied socket's ancestors would re-grant it"
                );
            }
        }
    }

    #[test]
    fn an_abi_below_9_with_a_connect_deny_is_noted_and_fails_closed_when_required() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("agent.sock");
        std::fs::write(&sock, b"").unwrap();
        let scope = SandboxScope {
            read_all: true,
            connect_deny: crate::sandbox::DenyPaths { paths: vec![sock] },
            ..Default::default()
        };
        // Required: the seal is Unavailable and the reason names the ABI.
        let status = apply_with_probe(&scope, true, &|| Ok(8)).unwrap();
        let r = reason(status);
        assert!(r.contains("connect deny not enforced"), "{r}");
        assert!(r.contains("ABI 8"), "{r}");
        assert!(r.contains("needs 9"), "{r}");
        // Not required: the seal would still apply and only the connect deny
        // would be dropped — but that path runs real landlock syscalls on this
        // thread, so it must not depend on the host kernel. Assert on the pure
        // notes function instead, which is what the applier reports.
        let plan = crate::landlock_plan::plan(&scope);
        assert!(!plan.connect.is_empty(), "the connect deny must carve");
        let notes = status_notes(&scope.network, &plan.net, &plan.connect, 8);
        let n = joined(notes);
        assert!(n.contains("connect deny not enforced"), "{n}");
        assert!(n.contains("ABI 8") && n.contains("needs 9"), "{n}");
    }

    #[test]
    fn an_abi_below_three_is_unavailable_and_named() {
        let scope = SandboxScope::default();
        for abi in [0, 1, 2] {
            let r = reason(apply_with_probe(&scope, true, &move || Ok(abi)).unwrap());
            assert!(
                r.contains(&format!("ABI {abi}")),
                "reason {r:?} must name the ABI"
            );
        }
    }

    /// Run this test binary again, running only `child_entry` in `mode`.
    fn run_child(mode: &str, tmp: &std::path::Path) -> (bool, String) {
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "landlock_apply::tests::child_entry",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("GAIT_LL_CHILD", mode)
            .env("GAIT_LL_TMP", tmp)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        (out.status.success(), text)
    }

    fn run_child_with(
        mode: &str,
        tmp: &std::path::Path,
        extra: &[(&str, String)],
    ) -> (bool, String) {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "landlock_apply::tests::child_entry",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("GAIT_LL_CHILD", mode)
        .env("GAIT_LL_TMP", tmp);
        for (k, v) in extra {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        (out.status.success(), text)
    }

    fn scoping_supported() -> bool {
        match probe_abi() {
            Ok(abi) if abi >= 6 => true,
            other => {
                eprintln!("skipped: scoping needs Landlock ABI 6 ({other:?})");
                false
            }
        }
    }

    fn kernel_supports() -> bool {
        match probe_abi() {
            Ok(abi) if abi >= 3 => true,
            other => {
                eprintln!("skipped: no usable Landlock here ({other:?})");
                false
            }
        }
    }

    /// Entry point of the re-executed child. A no-op in a normal run.
    #[test]
    fn child_entry() {
        let Ok(mode) = std::env::var("GAIT_LL_CHILD") else {
            return;
        };
        let tmp = PathBuf::from(std::env::var("GAIT_LL_TMP").unwrap());
        let inside = tmp.join("in");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let scope = match mode.as_str() {
            "netdeny" | "netall" => SandboxScope {
                read_all: true,
                network: if mode == "netall" {
                    crate::sandbox::NetworkPolicy::All
                } else {
                    crate::sandbox::NetworkPolicy::Deny
                },
                local_bind: true,
                ..Default::default()
            },
            "apply" | "scope" => SandboxScope {
                read_all: true,
                writable: vec![inside.clone()],
                ..Default::default()
            },
            _ => SandboxScope {
                readable: vec![inside.clone()],
                writable: vec![inside.clone()],
                ..Default::default()
            },
        };
        let status = apply_with_probe(&scope, true, &probe_abi).unwrap();
        println!("LL-STATUS:{status:?}");
        if mode == "scope" {
            let last_errno = || std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            let pid: libc::pid_t = std::env::var("GAIT_LL_PID").unwrap().parse().unwrap();
            match unsafe { libc::kill(pid, 0) } {
                0 => println!("LL-KILL0:ok"),
                _ => println!("LL-KILL0:err {}", last_errno()),
            }
            match unsafe { libc::kill(pid, libc::SIGTERM) } {
                0 => println!("LL-KILLTERM:ok"),
                _ => println!("LL-KILLTERM:err {}", last_errno()),
            }
            use std::os::linux::net::SocketAddrExt;
            let parent_name = std::env::var("GAIT_LL_ABSTRACT").unwrap().into_bytes();
            let parent_addr =
                std::os::unix::net::SocketAddr::from_abstract_name(&parent_name).unwrap();
            match std::os::unix::net::UnixStream::connect_addr(&parent_addr) {
                Ok(_) => println!("LL-ABSTRACT-CONNECT:ok"),
                Err(e) => println!("LL-ABSTRACT-CONNECT:err {}", e.raw_os_error().unwrap_or(0)),
            }
            // Signalling a process inside its own domain must still work.
            let mut own = Command::new("sleep").arg("60").spawn().unwrap();
            match unsafe { libc::kill(own.id() as libc::pid_t, libc::SIGTERM) } {
                0 => println!("LL-OWN-SIGNAL:ok"),
                _ => println!("LL-OWN-SIGNAL:err {}", last_errno()),
            }
            let own_status = own.wait().unwrap();
            println!("LL-OWN-WAIT:{own_status:?}");
            // Binding and connecting over its own abstract socket must work.
            let own_name = format!("gait-ll-child-{}", std::process::id()).into_bytes();
            let own_addr = std::os::unix::net::SocketAddr::from_abstract_name(&own_name).unwrap();
            match std::os::unix::net::UnixListener::bind_addr(&own_addr) {
                Ok(_) => match std::os::unix::net::UnixStream::connect_addr(&own_addr) {
                    Ok(_) => println!("LL-OWN-ABSTRACT:ok"),
                    Err(e) => println!("LL-OWN-ABSTRACT:err {}", e.raw_os_error().unwrap_or(0)),
                },
                Err(e) => println!("LL-OWN-ABSTRACT:err {}", e.raw_os_error().unwrap_or(0)),
            }
            shell_probe();
            return;
        }
        match std::net::TcpStream::connect(addr) {
            Ok(_) => println!("LL-CONNECT:ok"),
            Err(e) => println!("LL-CONNECT:err {:?}", e.raw_os_error()),
        }
        drop(listener);
        println!(
            "LL-INSIDE-WRITE:{}",
            std::fs::write(inside.join("w"), b"x").is_ok()
        );
        println!(
            "LL-OUTSIDE-WRITE:{}",
            std::fs::write(tmp.join("w"), b"x").is_ok()
        );
        println!("LL-INSIDE-READ:{}", std::fs::read(inside.join("f")).is_ok());
        println!(
            "LL-OUTSIDE-READ:{}",
            std::fs::read(tmp.join("outside.txt")).is_ok()
        );
        shell_probe();
    }

    fn shell_probe() {
        let sh = Command::new("/bin/sh")
            .args(["-c", "echo hi > /dev/null; echo shell-ok"])
            .output();
        println!(
            "LL-SHELL:{}",
            sh.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_else(|e| format!("failed {e}"))
        );
    }

    fn fixture() -> tempfile::TempDir {
        #[cfg(target_os = "linux")]
        let tmp = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
        #[cfg(not(target_os = "linux"))]
        let tmp = tempfile::tempdir().unwrap();
        for root in crate::sandbox::platform_system_reads() {
            assert!(
                !tmp.path().starts_with(root),
                "fixture dir {:?} must live outside every system-read root ({:?})",
                tmp.path(),
                root,
            );
        }
        std::fs::create_dir(tmp.path().join("in")).unwrap();
        std::fs::write(tmp.path().join("in/f"), b"x").unwrap();
        std::fs::write(tmp.path().join("outside.txt"), b"x").unwrap();
        tmp
    }

    #[test]
    fn apply_in_a_child_process_returns_active_on_a_landlock_kernel() {
        if !kernel_supports() {
            return;
        }
        let tmp = fixture();
        let (ok, out) = run_child("apply", tmp.path());
        assert!(ok, "child failed: {out}");
        assert!(out.contains("LL-STATUS:Active"), "{out}");
        assert!(out.contains("LL-INSIDE-WRITE:true"), "{out}");
        assert!(out.contains("LL-OUTSIDE-WRITE:false"), "{out}");
        assert!(
            out.contains("LL-OUTSIDE-READ:true"),
            "read_all keeps reads open: {out}"
        );
    }

    #[test]
    fn network_deny_blocks_tcp_connect_and_all_allows_it() {
        let abi = match probe_abi() {
            Ok(a) if a >= 4 => a,
            other => {
                eprintln!("skipped: network rules need Landlock ABI 4 ({other:?})");
                return;
            }
        };
        let _ = abi;
        let tmp = fixture();
        let (ok, out) = run_child("netdeny", tmp.path());
        assert!(ok, "child failed: {out}");
        assert!(
            out.contains(&format!("LL-CONNECT:err Some({})", libc::EACCES)),
            "{out}"
        );
        let (ok, out) = run_child("netall", tmp.path());
        assert!(ok, "child failed: {out}");
        assert!(
            out.contains("LL-CONNECT:ok"),
            "control (network All) must connect: {out}"
        );
        // A scope that allows all network and binds handles no network right;
        // the filesystem seal must still apply (it once failed with "empty
        // access-right" and the shell ran unsealed).
        assert!(
            out.contains("LL-STATUS:Active"),
            "network All + local_bind must still seal: {out}"
        );
    }

    #[test]
    fn confined_reads_keep_a_shell_working_and_deny_the_rest() {
        if !kernel_supports() {
            return;
        }
        let tmp = fixture();
        let (ok, out) = run_child("confined", tmp.path());
        assert!(ok, "child failed: {out}");
        assert!(out.contains("LL-STATUS:Active"), "{out}");
        assert!(out.contains("LL-INSIDE-READ:true"), "{out}");
        assert!(out.contains("LL-OUTSIDE-READ:false"), "{out}");
        assert!(out.contains("LL-OUTSIDE-WRITE:false"), "{out}");
        assert!(
            out.contains("LL-SHELL:shell-ok"),
            "shell must load libc and write /dev/null: {out}"
        );
    }

    /// Spawn the outside targets and run the child in "scope" mode with the
    /// parent's sleep pid and abstract name in its environment.
    fn run_scoped_child(
        tmp: &std::path::Path,
    ) -> (
        std::process::Child,
        std::os::unix::net::UnixListener,
        (bool, String),
    ) {
        use std::os::linux::net::SocketAddrExt;
        let sleeper = Command::new("sleep").arg("60").spawn().unwrap();
        let name = format!("gait-ll-parent-{}-{}", std::process::id(), sleeper.id()).into_bytes();
        let addr = std::os::unix::net::SocketAddr::from_abstract_name(&name).unwrap();
        let listener = std::os::unix::net::UnixListener::bind_addr(&addr).unwrap();
        let res = run_child_with(
            "scope",
            tmp,
            &[
                ("GAIT_LL_PID", sleeper.id().to_string()),
                ("GAIT_LL_ABSTRACT", String::from_utf8(name).unwrap()),
            ],
        );
        (sleeper, listener, res)
    }

    #[test]
    fn scoped_child_cannot_signal_or_connect_outside_its_domain() {
        if !scoping_supported() {
            return;
        }
        let tmp = fixture();
        let (mut sleeper, _listener, (ok, out)) = run_scoped_child(tmp.path());
        let alive = matches!(sleeper.try_wait(), Ok(None));
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
        assert!(
            out.contains(&format!("LL-KILL0:err {}", libc::EPERM)),
            "kill(0) on the outside pid must fail with EPERM ({}): {out}",
            libc::EPERM
        );
        assert!(
            out.contains(&format!("LL-KILLTERM:err {}", libc::EPERM)),
            "kill(SIGTERM) on the outside pid must fail with EPERM ({}): {out}",
            libc::EPERM
        );
        assert!(
            out.contains(&format!("LL-ABSTRACT-CONNECT:err {}", libc::EPERM)),
            "connecting to the parent's abstract socket must fail with EPERM ({}): {out}",
            libc::EPERM
        );
        assert!(
            alive,
            "the outside sleep must still be alive after the child's attempts: {out}"
        );
        assert!(ok, "child failed: {out}");
    }

    #[test]
    fn scoped_child_still_works_inside_its_own_domain() {
        if !scoping_supported() {
            return;
        }
        let tmp = fixture();
        let (mut sleeper, _listener, (ok, out)) = run_scoped_child(tmp.path());
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
        assert!(out.contains("LL-OWN-SIGNAL:ok"), "{out}");
        assert!(out.contains("LL-OWN-ABSTRACT:ok"), "{out}");
        assert!(out.contains("LL-SHELL:shell-ok"), "{out}");
        assert!(ok, "child failed: {out}");
    }
}

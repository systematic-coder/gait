//! What the kernel actually grants a sealed process, computed from the same
//! helpers the applier uses. Pure apart from the Linux ABI probe.

use crate::sandbox::SandboxScope;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnforcedNetwork {
    Off,
    TcpOff,
    WebPortsOnly,
    On,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnforcedListen {
    Any,
    Loopback,
    NoTcp,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnforcedLimits {
    pub read_all: bool,
    pub readable: Vec<PathBuf>,
    pub writable: Vec<PathBuf>,
    pub read_deny: Vec<PathBuf>,
    pub write_deny: Vec<PathBuf>,
    pub network: EnforcedNetwork,
    pub listen: EnforcedListen,
    pub deny_ancestors_list_only: bool,
}

#[derive(Debug, Clone, Copy)]
enum Platform {
    Linux {
        abi: i32,
    },
    // Built only off Linux by `enforced_limits`; the tests build it on every platform.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    MacOs,
}

/// The limits the kernel enforces for `scope` on this machine.
pub fn enforced_limits(scope: &SandboxScope) -> EnforcedLimits {
    #[cfg(target_os = "linux")]
    let platform = Platform::Linux {
        abi: crate::landlock_apply::probe_abi().unwrap_or(0),
    };
    #[cfg(target_os = "macos")]
    let platform = Platform::MacOs;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let platform = Platform::MacOs;
    for_platform(scope, platform)
}

fn for_platform(scope: &SandboxScope, platform: Platform) -> EnforcedLimits {
    use crate::landlock_plan::{
        effective_scope, granted_roots, granted_write_allows, net_plan, NET_ABI,
    };
    use crate::sandbox::sbpl;

    let read_deny = scope.read_deny.resolved();
    let write_deny = scope.write_deny.resolved();
    let mut all_denies = read_deny.clone();
    all_denies.extend(write_deny.iter().cloned());
    let denies_set: std::collections::BTreeSet<PathBuf> = all_denies.iter().cloned().collect();
    let has_deny_beneath = |p: &PathBuf| denies_set.iter().any(|d| d != p && d.starts_with(p));

    match platform {
        Platform::Linux { abi } => {
            let mut writable = granted_roots(&scope.writable, &all_denies);
            writable.extend(granted_write_allows(scope));
            writable.sort();
            writable.dedup();
            let readable = if scope.read_all {
                // Under read_all the kernel grants everything; the note says so
                // via `read_all`, so the explicit list stays empty.
                Vec::new()
            } else {
                let eff = effective_scope(scope);
                granted_roots(&eff.readable, &read_deny)
                    .into_iter()
                    .filter(|p| !writable.contains(p))
                    .collect()
            };
            let np = net_plan(scope);
            let (network, listen) = if abi < NET_ABI {
                (EnforcedNetwork::On, EnforcedListen::Any)
            } else {
                let network = if !np.handle_connect {
                    EnforcedNetwork::On
                } else if np.connect_ports.is_empty() {
                    EnforcedNetwork::TcpOff
                } else {
                    EnforcedNetwork::WebPortsOnly
                };
                let listen = if np.handle_bind {
                    EnforcedListen::NoTcp
                } else {
                    EnforcedListen::Any
                };
                (network, listen)
            };
            let deny_ancestors_list_only = writable.iter().any(|w| has_deny_beneath(w));
            EnforcedLimits {
                read_all: scope.read_all,
                readable,
                writable,
                read_deny,
                write_deny,
                network,
                listen,
                deny_ancestors_list_only,
            }
        }
        Platform::MacOs => {
            let (reads, writes, allows_in_deny) = sbpl::file_grants(scope);
            use crate::landlock_plan::{deny_set, is_denied};
            let read_deny_set = deny_set(&read_deny);
            let write_deny_set = deny_set(&write_deny);
            // Seatbelt denies reads and writes under read_deny, and writes only under write_deny.
            let mut writable = Vec::new();
            let mut moved_to_readable = Vec::new();
            for w in writes {
                if is_denied(&w, &read_deny_set) {
                    continue;
                }
                if is_denied(&w, &write_deny_set) {
                    moved_to_readable.push(w);
                } else {
                    writable.push(w);
                }
            }
            writable.extend(allows_in_deny);
            writable.sort();
            writable.dedup();
            let mut readable: Vec<PathBuf> = reads
                .into_iter()
                .filter(|p| !is_denied(p, &read_deny_set))
                .collect();
            readable.extend(moved_to_readable);
            readable.extend(
                crate::sandbox::MACOS_READ_DEFAULTS
                    .iter()
                    .filter(|p| !p.starts_with('@'))
                    .map(PathBuf::from),
            );
            readable.sort();
            readable.dedup();
            let network = match scope.network {
                crate::sandbox::NetworkPolicy::Deny => EnforcedNetwork::Off,
                _ => EnforcedNetwork::On,
            };
            let listen = if scope.local_bind {
                EnforcedListen::Loopback
            } else {
                EnforcedListen::None
            };
            EnforcedLimits {
                read_all: scope.read_all,
                readable: if scope.read_all { Vec::new() } else { readable },
                writable,
                read_deny,
                write_deny,
                network,
                listen,
                deny_ancestors_list_only: false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::{DenyPaths, NetworkPolicy};
    use std::path::Path;

    fn tmp() -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().canonicalize().unwrap();
        (d, p)
    }

    fn deny(p: &Path) -> DenyPaths {
        DenyPaths {
            paths: vec![p.to_path_buf()],
        }
    }

    #[test]
    fn linux_limits_list_only_what_the_planner_grants() {
        let (_d, r) = tmp();
        let existing = r.join("exists");
        let missing = r.join("missing");
        let outside = r.join("elsewhere");
        std::fs::create_dir_all(&existing).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let scope = SandboxScope {
            writable: vec![existing.clone(), missing.clone()],
            write_allow_in_deny: vec![outside.clone()],
            write_deny: deny(&r.join("nowhere")),
            ..Default::default()
        };
        let got = for_platform(&scope, Platform::Linux { abi: 4 });
        assert!(got.writable.contains(&existing));
        assert!(!got.writable.contains(&missing));
        assert!(!got.writable.contains(&outside));
        assert!(got.readable.contains(&PathBuf::from("/usr")));
    }

    #[test]
    fn linux_below_abi_4_reports_the_network_open() {
        let scope = SandboxScope {
            network: NetworkPolicy::Deny,
            ..Default::default()
        };
        let got = for_platform(&scope, Platform::Linux { abi: 3 });
        assert_eq!(got.network, EnforcedNetwork::On);
        assert_eq!(got.listen, EnforcedListen::Any);
    }

    #[test]
    fn macos_limits_do_not_list_the_root_directory() {
        let (_d, r) = tmp();
        let unrelated = r.join("unrelated");
        std::fs::create_dir_all(&unrelated).unwrap();
        let scope = SandboxScope {
            readable: vec![PathBuf::from("/usr")],
            write_allow_in_deny: vec![unrelated.clone()],
            ..Default::default()
        };
        let got = for_platform(&scope, Platform::MacOs);
        assert!(got.readable.contains(&PathBuf::from("/usr")));
        assert!(!got.readable.contains(&PathBuf::from("/")));
        assert!(!got.writable.contains(&unrelated));
    }

    #[test]
    fn macos_limits_follow_seatbelt_under_denies() {
        let (_d, r) = tmp();
        let repo = r.join("repo");
        let gait_inner = r.join("repo/gait/inner");
        let secret_inner = r.join("secret/inner");
        let secret_docs = r.join("secret/docs");
        let outputs = r.join("repo/gait/outputs");
        for p in [&repo, &gait_inner, &secret_inner, &secret_docs, &outputs] {
            std::fs::create_dir_all(p).unwrap();
        }
        let scope = SandboxScope {
            writable: vec![repo.clone(), gait_inner.clone(), secret_inner.clone()],
            readable: vec![secret_docs.clone()],
            write_deny: deny(&r.join("repo/gait")),
            read_deny: deny(&r.join("secret")),
            write_allow_in_deny: vec![outputs.clone()],
            read_all: false,
            ..Default::default()
        };
        let got = for_platform(&scope, Platform::MacOs);
        assert!(got.writable.contains(&repo));
        assert!(got.writable.contains(&outputs));
        assert!(!got.writable.contains(&gait_inner));
        assert!(!got.writable.contains(&secret_inner));
        assert!(got.readable.contains(&gait_inner));
        assert!(!got.readable.contains(&secret_inner));
        assert!(!got.readable.contains(&secret_docs));
    }
}

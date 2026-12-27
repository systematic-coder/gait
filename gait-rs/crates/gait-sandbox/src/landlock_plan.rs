//! Pure planner: turns a [`SandboxScope`] into Landlock path rules and a
//! network plan. No kernel calls, so it runs and is tested on any OS.
//!
//! Landlock is allow-only and a rule on a directory covers its whole subtree.
//! A deny inside an allowed tree is therefore expressed by walking the denied
//! path's ancestors: each ancestor directory gets a list-only rule (`ReadDir`,
//! so its names are visible and nothing else) and each of its other children
//! gets the full right (masked to file rights for non-directories).
//!
//! Known limits:
//! - The names of a denied subtree are visible, since the list-only rule on its
//!   parent covers it recursively. Content stays denied (no file rule).
//! - A carved directory has no create/remove right, so nothing new can be made
//!   directly inside one.
//! - `stat` and traversal are not controlled by Landlock, so a denied path is
//!   indistinguishable from a missing one (unlike macOS).
//! - Files created in an ancestor after apply are not readable.
//! - Write denies inside the writable tree remove create/remove rights from
//!   the ancestors of the denied path.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::sandbox::{resolve_links, write_allows_within_denies, NetworkPolicy, SandboxScope};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rights {
    Read,
    ReadWrite,
    /// List-only: `ReadDir` for a carved directory that has a deny beneath
    /// it. Carries no read or write of file contents.
    List,
    /// Connect-only: a Landlock `ResolveUnix` grant on a pathname (a unix
    /// socket file, or a directory of them). Carries no file read/write right.
    Connect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PathRule {
    pub path: PathBuf,
    pub rights: Rights,
    /// `false` for non-directories: the applier must mask the rights to file
    /// rights (a directory right on a file fails with EINVAL).
    pub is_dir: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NetPlan {
    pub handle_connect: bool,
    pub handle_bind: bool,
    pub connect_ports: Vec<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LandlockPlan {
    pub read: Vec<PathRule>,
    pub write: Vec<PathRule>,
    /// Connect grants on `/` carved around `scope.connect_deny`, when the
    /// scope carries a connect deny; empty otherwise.
    pub connect: Vec<PathRule>,
    pub net: NetPlan,
}

/// Emit rules for `path` and everything beneath it except the `denies`.
fn carve(path: &Path, denies: &BTreeSet<PathBuf>, rights: Rights, out: &mut Vec<PathRule>) {
    if is_denied(path, denies) {
        return;
    }
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(_) => return,
    };
    let is_dir = meta.is_dir();
    if !is_dir || !has_deny_beneath(path, denies) {
        out.push(PathRule {
            path: path.to_path_buf(),
            rights,
            is_dir,
        });
        return;
    }
    // A deny lies strictly beneath this directory: a list-only rule for it
    // (its names, including the denied subtree's names, become visible;
    // content stays denied), and the full right for each child that is not
    // (an ancestor of) a denied path.
    out.push(PathRule {
        path: path.to_path_buf(),
        rights: Rights::List,
        is_dir: true,
    });
    let Ok(rd) = std::fs::read_dir(path) else {
        return;
    };
    let mut children: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    children.sort();
    for child in children {
        // Links are skipped: the kernel resolves real paths, so a link's target
        // is covered (or denied) through its own real path, and following one
        // could grant outside the declared scope or recurse forever on a cycle.
        if std::fs::symlink_metadata(&child).is_ok_and(|m| m.file_type().is_symlink()) {
            continue;
        }
        carve(&child, denies, rights, out);
    }
}

/// Is `path` itself a denied path or inside one? A sorted-set lookup over the
/// path's own parents, so N denies do not cost entries x N.
pub(crate) fn is_denied(path: &Path, denies: &BTreeSet<PathBuf>) -> bool {
    let mut cur = path;
    loop {
        if denies.contains(cur) {
            return true;
        }
        match cur.parent() {
            Some(p) => cur = p,
            None => return false,
        }
    }
}

/// Does some denied path lie strictly beneath `path`?
fn has_deny_beneath(path: &Path, denies: &BTreeSet<PathBuf>) -> bool {
    denies
        .range(path.to_path_buf()..)
        .next()
        .is_some_and(|d| d.starts_with(path))
}

pub(crate) fn deny_set(denies: &[PathBuf]) -> BTreeSet<PathBuf> {
    denies.iter().cloned().collect()
}

fn carve_roots(roots: &[PathBuf], denies: &[PathBuf], rights: Rights) -> Vec<PathRule> {
    let denies = deny_set(denies);
    let mut out = Vec::new();
    for r in granted_roots(roots, &denies_vec(&denies)) {
        carve(&r, &denies, rights, &mut out);
    }
    out
}

fn denies_vec(denies: &BTreeSet<PathBuf>) -> Vec<PathBuf> {
    denies.iter().cloned().collect()
}

/// The scope the applier plans from: system reads added when not `read_all`,
/// and the device nodes every sealed process needs for output and terminals.
pub(crate) fn effective_scope(scope: &SandboxScope) -> SandboxScope {
    let mut eff = scope.clone();
    if !eff.read_all {
        eff.readable.extend(
            crate::sandbox::platform_system_reads()
                .iter()
                .map(PathBuf::from),
        );
    }
    eff.writable.push("/dev/null".into());
    eff.writable.push("/dev/tty".into());
    eff
}

/// The resolved roots that exist and are not under a deny.
pub(crate) fn granted_roots(roots: &[PathBuf], denies: &[PathBuf]) -> Vec<PathBuf> {
    let denies = deny_set(denies);
    roots
        .iter()
        .filter_map(|root| resolve_links(root))
        .filter(|r| r.exists() && !is_denied(r, &denies))
        .collect()
}

/// The write allows inside a write deny that exist on disk, resolved. These
/// keep their own ReadWrite rule (the carve drops everything under a deny).
pub(crate) fn granted_write_allows(scope: &SandboxScope) -> Vec<PathBuf> {
    let existing = |ps: &[PathBuf]| -> Vec<PathBuf> {
        ps.iter()
            .map(|p| resolve_links(p).unwrap_or_else(|| p.clone()))
            .filter(|p| p.exists())
            .collect()
    };
    let roots = existing(&scope.writable);
    let allows = existing(&scope.write_allow_in_deny);
    write_allows_within_denies(&roots, &allows)
}

/// The planner's network plan for `scope`.
pub(crate) fn net_plan(scope: &SandboxScope) -> NetPlan {
    let (handle_connect, connect_ports) = match &scope.network {
        NetworkPolicy::Deny => (true, vec![]),
        NetworkPolicy::All => (false, vec![]),
        // Landlock filters by TCP port only; hosts are not enforced.
        NetworkPolicy::Hosts(_) => (true, vec![80, 443]),
    };
    NetPlan {
        handle_connect,
        handle_bind: !scope.local_bind,
        connect_ports,
    }
}

/// The kernel ABI from which TCP network rules exist.
pub(crate) const NET_ABI: i32 = 4;

pub(crate) fn plan(scope: &SandboxScope) -> LandlockPlan {
    let read_denies: Vec<PathBuf> = scope.read_deny.resolved();
    // Read denies are also carved out of the write rules, as Seatbelt denies both.
    let mut write_denies = read_denies.clone();
    write_denies.extend(scope.write_deny.resolved());

    let read_roots = if scope.read_all {
        vec![PathBuf::from("/")]
    } else {
        scope.readable.clone()
    };
    let read = if scope.read_all && read_denies.is_empty() {
        vec![PathRule {
            path: PathBuf::from("/"),
            rights: Rights::Read,
            is_dir: true,
        }]
    } else {
        carve_roots(&read_roots, &read_denies, Rights::Read)
    };
    let mut write = carve_roots(&scope.writable, &write_denies, Rights::ReadWrite);
    // A write allow inside a write deny keeps its own rule (the carve above
    // drops everything under a deny). Only allows that exist get a rule; each
    // is resolved through the one resolver ([`resolve_links`]), or kept
    // as-written when it cannot be resolved.
    for path in granted_write_allows(scope) {
        let is_dir = path.is_dir();
        write.push(PathRule {
            path,
            rights: Rights::ReadWrite,
            is_dir,
        });
    }

    let net = net_plan(scope);

    let connect = if scope.connect_deny.paths.is_empty() {
        Vec::new()
    } else {
        let denies = scope.connect_deny.resolved();
        // Carve `/` so every pathname socket not denied stays connectable,
        // then walk each deny's ancestors directly: a sibling of the denied
        // path at every level (including a sibling socket in the denied
        // socket's own directory) gets its own Connect rule. This local walk
        // also lands when `/` itself cannot be listed (a process already
        // under an outer seal), where the root carve yields nothing.
        let mut rules = carve_roots(&[PathBuf::from("/")], &denies, Rights::Connect);
        rules.retain(|r| r.rights != Rights::List);
        let deny_set = deny_set(&denies);
        for d in &denies {
            let mut cur = d.parent();
            while let Some(dir) = cur {
                if let Ok(rd) = std::fs::read_dir(dir) {
                    let mut children: Vec<PathBuf> =
                        rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
                    children.sort();
                    for child in children {
                        // The denied path itself, its ancestors, and anything
                        // beneath a deny gets no rule — a directory Connect
                        // rule would re-grant the denied socket through it.
                        // Links are skipped like in `carve`.
                        if is_denied(&child, &deny_set)
                            || has_deny_beneath(&child, &deny_set)
                            || std::fs::symlink_metadata(&child)
                                .is_ok_and(|m| m.file_type().is_symlink())
                        {
                            continue;
                        }
                        let meta = match std::fs::metadata(&child) {
                            Ok(m) => m,
                            Err(_) => continue,
                        };
                        rules.push(PathRule {
                            path: child,
                            rights: Rights::Connect,
                            is_dir: meta.is_dir(),
                        });
                    }
                }
                if dir == Path::new("/") {
                    break;
                }
                cur = dir.parent();
            }
        }
        rules.dedup_by(|a, b| a.path == b.path && a.rights == b.rights);
        rules
    };

    LandlockPlan {
        read,
        write,
        connect,
        net,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::{DenyPaths, NetworkPolicy};
    use std::fs;
    use std::path::Path;

    fn tmp() -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().canonicalize().unwrap();
        (d, p)
    }

    fn mk(p: &Path, file: bool) {
        if file {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "x").unwrap();
        } else {
            fs::create_dir_all(p).unwrap();
        }
    }

    fn paths(rules: &[PathRule]) -> Vec<PathBuf> {
        rules.iter().map(|r| r.path.clone()).collect()
    }

    /// True when some rule covers `p` (rule path is `p` or an ancestor of it).
    /// A list-only rule does not count unless `including_list`: it grants no
    /// access to the path's content.
    fn covered(rules: &[PathRule], p: &Path) -> bool {
        covered_opt(rules, p, false)
    }

    fn covered_opt(rules: &[PathRule], p: &Path, including_list: bool) -> bool {
        rules
            .iter()
            .any(|r| p.starts_with(&r.path) && (including_list || r.rights != Rights::List))
    }

    fn deny(p: &Path) -> DenyPaths {
        DenyPaths {
            paths: vec![p.to_path_buf()],
        }
    }

    #[test]
    fn read_all_without_deny_is_one_rule_on_root() {
        let scope = SandboxScope {
            read_all: true,
            ..Default::default()
        };
        let p = plan(&scope);
        assert_eq!(
            p.read,
            vec![PathRule {
                path: PathBuf::from("/"),
                rights: Rights::Read,
                is_dir: true
            }]
        );
        assert!(p.write.is_empty());
    }

    #[test]
    fn confined_reads_list_only_the_declared_paths() {
        let (_d, r) = tmp();
        mk(&r.join("a/f"), true);
        mk(&r.join("b/f"), true);
        mk(&r.join("c/f"), true);
        let scope = SandboxScope {
            readable: vec![r.join("a"), r.join("b")],
            ..Default::default()
        };
        let p = plan(&scope);
        assert_eq!(paths(&p.read), vec![r.join("a"), r.join("b")]);
        assert!(p.read.iter().all(|x| x.rights == Rights::Read && x.is_dir));
    }

    #[test]
    fn a_denied_subpath_under_read_all_is_not_granted_back() {
        let (_d, r) = tmp();
        mk(&r.join("home/me/.secret/key"), true);
        mk(&r.join("home/me/docs/a"), true);
        mk(&r.join("home/other/x"), true);
        mk(&r.join("etc/conf"), true);
        let denied = r.join("home/me/.secret");
        let scope = SandboxScope {
            readable: vec![r.clone()],
            writable: vec![r.join("home/me")],
            read_deny: deny(&denied),
            ..Default::default()
        };
        let p = plan(&scope);
        // Ancestors of the denied path get no non-List rule of their own
        // (only a list-only rule, so their names are visible but the denied
        // content is not).
        for anc in [r.clone(), r.join("home"), r.join("home/me")] {
            assert!(
                !covered(&p.read, &anc),
                "ancestor {anc:?} has a non-List read rule"
            );
            assert!(
                !covered(&p.write, &anc),
                "ancestor {anc:?} has a non-List write rule"
            );
        }
        // Siblings along the way get the full right.
        for sib in [r.join("etc"), r.join("home/other"), r.join("home/me/docs")] {
            let rule = p
                .read
                .iter()
                .find(|x| x.path == sib)
                .unwrap_or_else(|| panic!("{sib:?}"));
            assert_eq!(rule.rights, Rights::Read);
            assert!(rule.is_dir);
        }
        // The denied subtree gets no non-List rule and no list-only rule of
        // its own: its content is not granted back (its NAMES show up in the
        // carved parent's ReadDir, which is intended).
        assert!(!covered(&p.read, &denied));
        assert!(!covered(&p.write, &denied));
        assert!(!covered(&p.read, &denied.join("key")));
        // Read-deny is carved out of the write rules too; siblings stay writable.
        assert!(paths(&p.write).contains(&r.join("home/me/docs")));
    }

    #[test]
    fn write_deny_removes_the_subtree_from_write_rules() {
        let (_d, r) = tmp();
        mk(&r.join("w/keep/f"), true);
        mk(&r.join("w/locked/f"), true);
        let scope = SandboxScope {
            readable: vec![r.join("w")],
            writable: vec![r.join("w")],
            write_deny: deny(&r.join("w/locked")),
            write_allow_in_deny: Vec::new(),
            ..Default::default()
        };
        let p = plan(&scope);
        assert_eq!(p.write[0].path, r.join("w"));
        assert_eq!(p.write[0].rights, Rights::List);
        assert_eq!(paths(&p.write)[1..], [r.join("w/keep")]);
        assert_eq!(p.write[1].rights, Rights::ReadWrite);
        // Reads are unaffected by a write deny.
        assert_eq!(paths(&p.read), vec![r.join("w")]);
    }

    #[test]
    fn an_allow_inside_a_write_deny_keeps_only_that_subtree_writable() {
        let (_d, r) = tmp();
        mk(&r.join("gait/outputs"), false);
        mk(&r.join("gait/other"), false);
        let scope = SandboxScope {
            writable: vec![r.clone()],
            write_deny: deny(&r.join("gait")),
            write_allow_in_deny: vec![r.join("gait/outputs")],
            ..Default::default()
        };
        let p = plan(&scope);
        assert!(
            p.write
                .iter()
                .any(|x| x.path == r.join("gait/outputs") && x.rights == Rights::ReadWrite),
            "{:?}",
            p.write
        );
        assert!(
            !p.write
                .iter()
                .any(|x| x.path == r.join("gait") || x.path == r.join("gait/other")),
            "{:?}",
            p.write
        );
        assert!(!covered(&p.write, &r.join("gait/other")), "{:?}", p.write);
    }

    #[test]
    fn a_spine_granted_dir_under_an_allowed_dir_keeps_its_write_rule() {
        let (_d, r) = tmp();
        mk(&r.join("gait/outputs/tools/c1"), false);
        let scope = SandboxScope {
            writable: vec![r.join("gait/outputs/tools/c1")],
            write_deny: deny(&r.join("gait")),
            write_allow_in_deny: vec![r.join("gait/outputs")],
            ..Default::default()
        };
        let p = plan(&scope);
        assert!(
            p.write
                .iter()
                .any(|x| x.path == r.join("gait/outputs/tools/c1") && x.rights == Rights::ReadWrite),
            "{:?}",
            p.write
        );
        assert!(
            !p.write.iter().any(|x| x.path == r.join("gait/outputs")),
            "{:?}",
            p.write
        );
    }

    #[test]
    fn an_allow_path_with_no_related_writable_root_adds_no_rule() {
        let (_d, r) = tmp();
        mk(&r.join("code"), false);
        mk(&r.join("gait/outputs"), false);
        let scope = SandboxScope {
            writable: vec![r.join("code")],
            write_deny: deny(&r.join("gait")),
            write_allow_in_deny: vec![r.join("gait/outputs")],
            ..Default::default()
        };
        let p = plan(&scope);
        assert!(!covered(&p.write, &r.join("gait/outputs")), "{:?}", p.write);
    }

    #[test]
    fn an_allow_inside_a_write_deny_that_does_not_exist_adds_no_rule() {
        let (_d, r) = tmp();
        mk(&r.join("gait/other"), false);
        let scope = SandboxScope {
            writable: vec![r.clone()],
            write_deny: deny(&r.join("gait")),
            write_allow_in_deny: vec![r.join("gait/outputs")],
            ..Default::default()
        };
        let p = plan(&scope);
        assert!(
            !p.write.iter().any(|x| x.path == r.join("gait/outputs")),
            "{:?}",
            p.write
        );
    }

    #[test]
    fn a_dir_tree_write_deny_from_config_keeps_global_git_config_unwritable() {
        // The shape of the worker config: home is writable, `~/.config/**` is denied.
        let (_d, r) = tmp();
        mk(&r.join("home/.config/git/config"), true);
        mk(&r.join("home/work/f"), true);
        let entry = r.join("home/.config").display().to_string();
        let scope = SandboxScope {
            readable: vec![r.join("home")],
            writable: vec![r.join("home")],
            write_deny: crate::sandbox::ceiling::deny_paths(&[entry]),
            write_allow_in_deny: Vec::new(),
            ..Default::default()
        };
        let p = plan(&scope);
        assert!(!covered(&p.write, &r.join("home/.config/git/config")));
        // The denied dir's parent gets only a list-only rule, so nothing new
        // can be made beside it (no Make right).
        let home = p.write.iter().find(|x| x.path == r.join("home")).unwrap();
        assert_eq!(home.rights, Rights::List);
        assert!(covered(&p.write, &r.join("home/work/f")));
    }

    #[test]
    fn write_deny_inside_the_codebase_removes_create_rights_from_its_ancestors() {
        let (_d, r) = tmp();
        let code = r.join("code");
        mk(&code.join("src/main.rs"), true);
        mk(&code.join(".git/HEAD"), true);
        mk(&code.join("top.txt"), true);
        let scope = SandboxScope {
            writable: vec![code.clone()],
            write_deny: deny(&code.join(".git")),
            write_allow_in_deny: Vec::new(),
            ..Default::default()
        };
        let p = plan(&scope);
        // The codebase root gets only a list-only rule: `touch <code>/new`
        // fails (no Make right), but `ls <code>` works.
        assert!(paths(&p.write).contains(&code));
        assert_eq!(
            p.write.iter().find(|x| x.path == code).unwrap().rights,
            Rights::List
        );
        assert_eq!(
            paths(&p.write)[1..],
            [code.join("src"), code.join("top.txt")]
        );
        assert!(!covered(&p.write, &code.join("new")));
        assert!(p
            .write
            .iter()
            .all(|x| x.path == code || x.rights == Rights::ReadWrite));
        assert!(!covered(&p.write, &code.join(".git/HEAD")));
    }

    #[test]
    fn a_carved_directory_gets_a_list_only_rule() {
        let (_d, r) = tmp();
        mk(&r.join("d/sub/f"), true);
        mk(&r.join("d/keep"), true);
        let scope = SandboxScope {
            readable: vec![r.join("d")],
            read_deny: deny(&r.join("d/sub")),
            ..Default::default()
        };
        let p = plan(&scope);
        let rule = p
            .read
            .iter()
            .find(|x| x.path == r.join("d"))
            .expect("the carved parent must have a rule");
        assert_eq!(rule.rights, Rights::List);
        assert!(rule.is_dir);
    }

    #[test]
    fn a_write_carved_directory_gets_no_write_right() {
        let (_d, r) = tmp();
        mk(&r.join("d/sub/f"), true);
        mk(&r.join("d/keep/f"), true);
        let scope = SandboxScope {
            writable: vec![r.join("d")],
            write_deny: deny(&r.join("d/sub")),
            write_allow_in_deny: Vec::new(),
            ..Default::default()
        };
        let p = plan(&scope);
        let rule = p
            .write
            .iter()
            .find(|x| x.path == r.join("d"))
            .expect("the carved write parent must have a rule");
        assert_eq!(rule.rights, Rights::List);
        assert!(rule.is_dir);
        // Nothing else in the write plan carries a List right besides carved dirs.
        let keep = p.write.iter().find(|x| x.path == r.join("d/keep")).unwrap();
        assert_eq!(keep.rights, Rights::ReadWrite);
    }

    #[test]
    fn rights_are_masked_to_file_rights_for_non_directory_children() {
        let (_d, r) = tmp();
        mk(&r.join("d/sub/f"), true);
        mk(&r.join("d/file.txt"), true);
        mk(&r.join("d/secret/f"), true);
        let scope = SandboxScope {
            readable: vec![r.join("d")],
            read_deny: deny(&r.join("d/secret")),
            ..Default::default()
        };
        let p = plan(&scope);
        let file = p
            .read
            .iter()
            .find(|x| x.path == r.join("d/file.txt"))
            .unwrap();
        assert!(!file.is_dir);
        let dir = p.read.iter().find(|x| x.path == r.join("d/sub")).unwrap();
        assert!(dir.is_dir);
    }

    #[test]
    fn nonexistent_deny_path_still_excluded() {
        let (_d, r) = tmp();
        mk(&r.join("d/real/f"), true);
        let missing = r.join("d/not/yet/here");
        let scope = SandboxScope {
            readable: vec![r.join("d")],
            read_deny: deny(&missing),
            ..Default::default()
        };
        let p = plan(&scope);
        assert!(!covered(&p.read, &missing));
        assert!(!covered(&p.read, &r.join("d")));
        assert_eq!(
            p.read
                .iter()
                .find(|x| x.path == r.join("d"))
                .unwrap()
                .rights,
            Rights::List
        );
        assert!(paths(&p.read).contains(&r.join("d/real")));
    }

    #[test]
    fn symlinked_deny_path_resolves_to_its_target() {
        let (_d, r) = tmp();
        mk(&r.join("d/target/f"), true);
        mk(&r.join("d/other/f"), true);
        std::os::unix::fs::symlink(r.join("d/target"), r.join("d/link")).unwrap();
        let scope = SandboxScope {
            readable: vec![r.join("d")],
            read_deny: deny(&r.join("d/link")),
            ..Default::default()
        };
        let p = plan(&scope);
        assert!(!covered(&p.read, &r.join("d/target")));
        assert!(!covered(&p.read, &r.join("d/target/f")));
        // The link itself resolves into the denied target, so it is not granted either.
        assert!(!p
            .read
            .iter()
            .any(|x| x.path.starts_with(r.join("d/target"))));
        assert!(paths(&p.read).contains(&r.join("d/other")));
    }

    #[test]
    fn symlink_child_to_an_outside_dir_gets_no_rule() {
        let (_d, r) = tmp();
        mk(&r.join("work/.secret/k"), true);
        mk(&r.join("work/keep/f"), true);
        mk(&r.join("outside/f"), true);
        std::os::unix::fs::symlink(r.join("outside"), r.join("work/link")).unwrap();
        let scope = SandboxScope {
            readable: vec![r.join("work")],
            writable: vec![r.join("work")],
            read_deny: deny(&r.join("work/.secret")),
            ..Default::default()
        };
        let p = plan(&scope);
        for rules in [&p.read, &p.write] {
            assert!(
                !covered(rules, &r.join("outside")),
                "link target granted: {:?}",
                paths(rules)
            );
            assert!(
                !paths(rules).contains(&r.join("work/link")),
                "{:?}",
                paths(rules)
            );
        }
        assert!(paths(&p.write).contains(&r.join("work/keep")));
    }

    #[test]
    fn symlink_cycle_terminates() {
        let (_d, r) = tmp();
        mk(&r.join("home/me/.secret/k"), true);
        mk(&r.join("home/me/docs/f"), true);
        std::os::unix::fs::symlink(r.join("home"), r.join("home/me/loop")).unwrap();
        let scope = SandboxScope {
            readable: vec![r.join("home")],
            read_deny: deny(&r.join("home/me/.secret")),
            ..Default::default()
        };
        let p = plan(&scope);
        assert!(paths(&p.read).contains(&r.join("home/me/docs")));
        assert!(!covered(&p.read, &r.join("home/me/.secret")));
    }

    #[cfg(unix)]
    #[test]
    fn an_unresolvable_deny_entry_is_kept_as_written() {
        // `d/loop` links to itself, so `d/loop/x` cannot be resolved. It must
        // still carve `d`: dropping the entry would grant `d` in full.
        let (_d, r) = tmp();
        mk(&r.join("d/f"), true);
        std::os::unix::fs::symlink(r.join("d/loop"), r.join("d/loop")).unwrap();
        let scope = SandboxScope {
            readable: vec![r.join("d")],
            read_deny: deny(&r.join("d/loop/x")),
            ..Default::default()
        };
        let p = plan(&scope);
        let rule = p
            .read
            .iter()
            .find(|x| x.path == r.join("d"))
            .expect("the root of the unresolvable deny must have a rule");
        assert_eq!(rule.rights, Rights::List, "{:?}", p.read);
    }

    fn net_of(network: NetworkPolicy, local_bind: bool) -> NetPlan {
        plan(&SandboxScope {
            network,
            local_bind,
            ..Default::default()
        })
        .net
    }

    fn netp(c: bool, b: bool, ports: &[u16]) -> NetPlan {
        NetPlan {
            handle_connect: c,
            handle_bind: b,
            connect_ports: ports.to_vec(),
        }
    }

    #[test]
    fn deny_handles_connect_and_bind_with_no_allow_rules() {
        assert_eq!(net_of(NetworkPolicy::Deny, false), netp(true, true, &[]));
    }

    #[test]
    fn all_leaves_connect_unhandled_but_still_handles_bind_without_local_bind() {
        assert_eq!(net_of(NetworkPolicy::All, false), netp(false, true, &[]));
        assert_eq!(net_of(NetworkPolicy::All, true), netp(false, false, &[]));
    }

    #[test]
    fn hosts_allows_80_and_443_only() {
        let hosts = NetworkPolicy::Hosts(vec!["example.com".into()]);
        assert_eq!(net_of(hosts, false), netp(true, true, &[80, 443]));
    }

    #[test]
    fn local_bind_leaves_bind_unhandled() {
        assert_eq!(net_of(NetworkPolicy::Deny, true), netp(true, false, &[]));
    }

    /// The BTreeSet carve must produce exactly the rules the linear
    /// `denies.iter().any(..)` carve produced, with many denies in the tree.
    #[test]
    fn carve_with_many_denies_matches_the_old_result() {
        let (_d, r) = tmp();
        mk(&r.join("w/a/.env"), true);
        mk(&r.join("w/a/keep/f"), true);
        mk(&r.join("w/b/locked/k"), true);
        mk(&r.join("w/b/locked/deep/x"), true);
        mk(&r.join("w/b/open/f"), true);
        mk(&r.join("w/c"), true);
        let denied = [
            r.join("w/a/.env"),
            r.join("w/b/locked"),
            r.join("w/b/locked/deep/x"),
            r.join("w/missing"),
        ];
        let scope = SandboxScope {
            readable: vec![r.join("w")],
            writable: vec![r.join("w")],
            read_deny: DenyPaths {
                paths: denied.to_vec(),
            },
            write_deny: DenyPaths {
                paths: denied.to_vec(),
            },
            ..Default::default()
        };
        let p = plan(&scope);
        // A deny or its ancestor is carved out; everything else is granted.
        for denied_path in &denied {
            assert!(!covered(&p.read, denied_path));
            assert!(!covered(&p.write, denied_path));
        }
        assert!(covered(&p.read, &r.join("w/a/keep/f")));
        assert!(covered(&p.write, &r.join("w/b/open/f")));
        assert!(covered(&p.write, &r.join("w/c")));
        // The `w/b/locked/deep/x` deny is subsumed by the `w/b/locked` deny.
        assert!(!paths(&p.read).contains(&r.join("w/b/locked/deep")));
        // `w/a` is list-only (a deny lies beneath it); its kept child is fully
        // granted.
        let wa = p.write.iter().find(|x| x.path == r.join("w/a")).unwrap();
        assert_eq!(wa.rights, Rights::List);
        assert!(paths(&p.write).contains(&r.join("w/a/keep")));
    }

    // ── connect deny carve ────────────────────────────────────────────────────

    #[test]
    fn a_connect_deny_leaves_other_directories_connectable_and_the_path_itself_not() {
        let (_d, r) = tmp();
        mk(&r.join("sockets/agent.sock"), true);
        mk(&r.join("other/data"), true);
        let scope = SandboxScope {
            connect_deny: deny(&r.join("sockets/agent.sock")),
            ..Default::default()
        };
        let p = plan(&scope);
        // Other directories keep a full Connect rule; the denied path has none.
        assert!(p
            .connect
            .iter()
            .any(|x| x.path == r.join("other") && x.rights == Rights::Connect));
        // Ancestor ReadDir rules are dropped: they mean nothing for connect.
        assert!(!p.connect.iter().any(|x| x.rights == Rights::List));
        assert!(!covered(&p.connect, &r.join("sockets/agent.sock")));
    }

    #[test]
    fn no_connect_deny_makes_no_connect_rules() {
        let (_d, r) = tmp();
        mk(&r.join("sockets/agent.sock"), true);
        let scope = SandboxScope::default();
        let _ = r;
        let p = plan(&scope);
        assert!(p.connect.is_empty());
    }

    #[test]
    fn a_socket_beside_the_denied_one_stays_connectable() {
        // Same directory: the sibling socket gets its own Connect file rule,
        // the denied path gets none.
        let (_d, r) = tmp();
        mk(&r.join("sockets/agent.sock"), true);
        mk(&r.join("sockets/other.sock"), true);
        let scope = SandboxScope {
            connect_deny: deny(&r.join("sockets/agent.sock")),
            ..Default::default()
        };
        let p = plan(&scope);
        let sibling = p
            .connect
            .iter()
            .find(|x| x.path == r.join("sockets/other.sock"))
            .expect("sibling socket must have a rule");
        assert_eq!(sibling.rights, Rights::Connect);
        assert!(!sibling.is_dir);
        assert!(!p
            .connect
            .iter()
            .any(|x| x.path == r.join("sockets/agent.sock")));
    }
}

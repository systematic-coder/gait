//! Depth-first walk that turns deny globs into exact paths for Landlock.
//!
//! Landlock has no name or wildcard rules, so a `**/.env` deny is enforced by
//! walking the granted trees at seal time and collecting every path the globs
//! match; the matches are then carved out like any exact deny. The walk never
//! follows symlinks and skips directories that are known to be large and free
//! of the secret shapes these globs target.

use std::error::Error;
use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Instant;

use gait_platform::{NativePlatform, Platform};

use crate::sandbox::ceiling::DenyGlob;

/// Default per-root cap on walked entries (`WalkLimits::default`).
pub const DEFAULT_MAX_ENTRIES: usize = 5_000_000;
/// Default per-root cap on walk duration in milliseconds (`WalkLimits::default`).
pub const DEFAULT_MAX_MILLIS: u64 = 30_000;

/// Per-root caps for one walk. A cap hit is a loud error, never a silent pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkLimits {
    pub max_entries: usize,
    pub max_millis: u64,
}

impl Default for WalkLimits {
    fn default() -> Self {
        WalkLimits {
            max_entries: DEFAULT_MAX_ENTRIES,
            max_millis: DEFAULT_MAX_MILLIS,
        }
    }
}

/// The walk of one root hit its entry or time cap. The call fails loudly
/// before any command runs; it never continues unsealed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkCapHit {
    pub root: PathBuf,
    pub entries: usize,
    pub millis: u64,
}

impl fmt::Display for WalkCapHit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "name-deny walk of root {} hit its cap after {} entries / {} ms; \
             narrow the scope's readable/writable roots or drop the deny glob",
            self.root.display(),
            self.entries,
            self.millis
        )
    }
}

impl Error for WalkCapHit {}

/// Why one walk failed. Both variants are loud: the call fails before any
/// command runs; there is never a silent skip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalkError {
    /// The walk of one root hit its entry or time cap.
    Capped(WalkCapHit),
    /// A directory could not be listed (e.g. permission denied). This fails
    /// the walk: skipping it would be fail-open (a 0300 directory's files
    /// can still be opened by name, so they must be found another way —
    /// here, by refusing to run at all). Only NotFound (a race) is skipped.
    Unreadable { dir: PathBuf },
}

impl fmt::Display for WalkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WalkError::Capped(hit) => hit.fmt(f),
            WalkError::Unreadable { dir } => write!(
                f,
                "name-deny walk could not list directory {}: \
                 narrow the scope's readable/writable roots or drop the deny glob",
                dir.display()
            ),
        }
    }
}

impl Error for WalkError {}

impl From<WalkCapHit> for WalkError {
    fn from(hit: WalkCapHit) -> Self {
        WalkError::Capped(hit)
    }
}

/// Directory names that are never descended into.
const SKIP_DIR_NAMES: [&str; 3] = [".git", "target", "node_modules"];

/// Paths under the given home directory that are never descended into. Each
/// entry is canonicalised so the comparison works when `$HOME` itself is a
/// symlink (e.g. macOS `/home/x` -> `/Users/x`): the walk's paths come from
/// canonicalised roots, so comparing against an uncanonicalised home would
/// never match and the skip would silently not apply.
fn home_skip_paths_for(home: &Path) -> Vec<PathBuf> {
    [".cache", ".cargo", ".rustup"]
        .iter()
        .map(|d| home.join(d))
        .map(|p| p.canonicalize().unwrap_or(p))
        .collect()
}

fn home_skip_paths() -> Vec<PathBuf> {
    match NativePlatform.home_dir() {
        Some(home) => home_skip_paths_for(&home),
        None => Vec::new(),
    }
}

fn is_skipped(path: &Path, home_skips: &[PathBuf]) -> bool {
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if SKIP_DIR_NAMES.contains(&name) {
            return true;
        }
    }
    home_skips.iter().any(|s| path == s)
}

/// Expand deny globs into exact paths by walking each root depth-first.
///
/// Symlinks are never followed. The skip-list directories are not descended
/// into. A matched path (file or directory) is returned and a matched
/// directory is not walked further. Every root is walked (a root nested in
/// another is not skipped: the outer walk may pass it by through a skipped
/// symlink). The result is sorted and deduplicated.
pub fn expand_name_denies(
    globs: &[DenyGlob],
    roots: &[PathBuf],
    limits: &WalkLimits,
) -> Result<Vec<PathBuf>, WalkError> {
    let home_skips = home_skip_paths();
    // Canonicalize where possible so "inside another root" is robust; keep the
    // original path when the root does not exist.
    let mut sorted: Vec<PathBuf> = roots.to_vec();
    sorted.sort();
    sorted.dedup();
    let mut out: Vec<PathBuf> = Vec::new();
    for root in sorted {
        let canon = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        walk_root(&canon, globs, &home_skips, limits, &mut out)?;
    }
    out.sort();
    out.dedup();
    Ok(out)
}

fn walk_root(
    root: &Path,
    globs: &[DenyGlob],
    home_skips: &[PathBuf],
    limits: &WalkLimits,
    out: &mut Vec<PathBuf>,
) -> Result<(), WalkError> {
    // A readable/writable grant can be a single file, not a directory:
    // read_dir on it fails with NotADirectory, which must be skipped (the
    // root itself can never contain denied names), not fail the whole walk.
    match std::fs::symlink_metadata(root) {
        Ok(meta) if !meta.is_dir() => return Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        _ => {}
    }
    let start = Instant::now();
    let mut entries: usize = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                // A race with deletion: the directory is gone, nothing to walk.
                continue;
            }
            Err(_) => {
                return Err(WalkError::Unreadable {
                    dir: dir.to_path_buf(),
                })
            }
        };
        let mut children: Vec<PathBuf> = Vec::new();
        for entry in rd {
            match entry {
                Ok(e) => children.push(e.path()),
                // A per-entry race with deletion: the entry is gone, skip it.
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                // Any other per-entry failure fails the walk loudly; there
                // is no silent skip.
                Err(_) => {
                    return Err(WalkError::Unreadable {
                        dir: dir.to_path_buf(),
                    })
                }
            }
        }
        children.sort();
        for child in children {
            entries += 1;
            if entries > limits.max_entries {
                return Err(WalkError::Capped(WalkCapHit {
                    root: root.to_path_buf(),
                    entries,
                    millis: start.elapsed().as_millis() as u64,
                }));
            }
            if start.elapsed().as_millis() as u64 > limits.max_millis {
                return Err(WalkError::Capped(WalkCapHit {
                    root: root.to_path_buf(),
                    entries,
                    millis: start.elapsed().as_millis() as u64,
                }));
            }
            let Ok(meta) = std::fs::symlink_metadata(&child) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                // A symlink is never followed. But a link whose own NAME
                // matches a deny glob (a link literally called `.env`) is
                // denied by name — the target path itself is what a Landlock
                // exact-deny carve-out covers, and the link must not be
                // silently skipped just because its target could contain
                // anything. Other symlinks stay skipped.
                if globs.iter().any(|g| g.matches(&child)) {
                    out.push(child);
                }
                continue;
            }
            if is_skipped(&child, home_skips) {
                continue;
            }
            if globs.iter().any(|g| g.matches(&child)) {
                out.push(child);
                // A matched directory is denied wholesale: do not walk it.
                continue;
            }
            if meta.is_dir() {
                stack.push(child);
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::sandbox::ceiling::compile_deny_glob;
    use std::fs;

    fn tmp() -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().canonicalize().unwrap();
        (d, p)
    }

    fn globs(patterns: &[&str]) -> Vec<DenyGlob> {
        patterns
            .iter()
            .map(|p| compile_deny_glob(p).unwrap())
            .collect()
    }

    #[test]
    fn finds_name_matches_at_any_depth() {
        let (_d, r) = tmp();
        fs::create_dir_all(r.join("a/b/c")).unwrap();
        fs::write(r.join("a/b/c/.env"), "x").unwrap();
        fs::write(r.join("x.jwk"), "x").unwrap();
        fs::write(r.join("a/plain.txt"), "x").unwrap();
        // A root inside another root must not produce duplicates.
        let found = expand_name_denies(
            &globs(&["**/.env", "**/*.jwk"]),
            &[r.clone(), r.join("a")],
            &WalkLimits::default(),
        )
        .unwrap();
        assert_eq!(found, vec![r.join("a/b/c/.env"), r.join("x.jwk")]);
    }

    #[test]
    fn skips_the_skip_list_and_does_not_follow_symlinks() {
        let (_d, r) = tmp();
        fs::create_dir_all(r.join("node_modules/q")).unwrap();
        fs::write(r.join("node_modules/q/.env"), "x").unwrap();
        fs::create_dir_all(r.join(".git/hooks")).unwrap();
        fs::write(r.join(".git/hooks/.env"), "x").unwrap();
        fs::create_dir_all(r.join("target/debug")).unwrap();
        fs::write(r.join("target/debug/.env"), "x").unwrap();
        // A symlink whose target directory contains a matching name: not followed.
        let outside_dir = tempfile::tempdir().unwrap();
        let outside = outside_dir.path().canonicalize().unwrap();
        fs::write(outside.join(".env"), "x").unwrap();
        std::os::unix::fs::symlink(outside, r.join("link")).unwrap();
        fs::create_dir_all(r.join("keep")).unwrap();
        fs::write(r.join("keep/.env"), "x").unwrap();
        let found =
            expand_name_denies(&globs(&["**/.env"]), &[r.clone()], &WalkLimits::default()).unwrap();
        assert_eq!(found, vec![r.join("keep/.env")]);
    }

    #[test]
    fn a_matched_directory_is_returned_without_its_children() {
        let (_d, r) = tmp();
        fs::create_dir_all(r.join("secret/inner")).unwrap();
        fs::write(r.join("secret/inner/.env"), "x").unwrap();
        fs::write(r.join("secret/data"), "x").unwrap();
        fs::write(r.join("open.txt"), "x").unwrap();
        let found =
            expand_name_denies(&globs(&["**/secret"]), &[r.clone()], &WalkLimits::default())
                .unwrap();
        assert_eq!(found, vec![r.join("secret")]);
    }

    #[test]
    fn a_file_root_is_skipped_without_failing_the_walk() {
        let (_d, r) = tmp();
        fs::write(r.join("plain.txt"), "x").unwrap();
        fs::write(r.join(".env"), "x").unwrap();
        // A grant can be a single file: read_dir on it fails with
        // NotADirectory, which must not abort the whole walk.
        let found = expand_name_denies(
            &globs(&["**/.env"]),
            &[r.join("plain.txt"), r.clone()],
            &WalkLimits::default(),
        )
        .unwrap();
        assert_eq!(found, vec![r.join(".env")]);
    }

    #[test]
    fn a_cap_hit_names_the_root() {
        let (_d, r) = tmp();
        fs::create_dir_all(r.join("d")).unwrap();
        fs::write(r.join("d/a"), "x").unwrap();
        fs::write(r.join("d/b"), "x").unwrap();
        let err = expand_name_denies(
            &globs(&["**/.env"]),
            &[r.join("d")],
            &WalkLimits {
                max_entries: 1,
                max_millis: 5_000,
            },
        )
        .unwrap_err();
        match err {
            WalkError::Capped(cap) => {
                assert_eq!(cap.root, r.join("d"));
                assert_eq!(cap.entries, 2);
                let msg = cap.to_string();
                assert!(msg.contains("readable"), "{msg}");
            }
            WalkError::Unreadable { dir } => {
                panic!("expected a cap hit, got Unreadable {{ dir: {dir:?} }}")
            }
        }
    }

    #[test]
    fn an_unlistable_directory_fails_the_walk_loudly() {
        if unsafe { libc::geteuid() } == 0 {
            // Root can list a 000 directory; the failure cannot be reproduced.
            return;
        }
        let (_d, r) = tmp();
        fs::create_dir_all(r.join("sealed")).unwrap();
        fs::write(r.join("sealed/.env"), "x").unwrap();
        let path = r.join("sealed");
        let mut perms = fs::metadata(&path).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o000);
        fs::set_permissions(&path, perms.clone()).unwrap();
        // Restore the mode before the tempdir drops: dropping a tempdir with
        // a 000 directory inside would itself fail to clean up.
        struct Restore<'a>(&'a Path, std::fs::Permissions);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                let _ = fs::set_permissions(self.0, self.1.clone());
            }
        }
        let _restore = Restore(&path, {
            let mut p = fs::metadata(&path).unwrap().permissions();
            p.set_mode(0o755);
            p
        });
        let err = expand_name_denies(&globs(&["**/.env"]), &[r.clone()], &WalkLimits::default())
            .unwrap_err();
        assert_eq!(
            err,
            WalkError::Unreadable { dir: path.clone() },
            "an unlistable directory must fail the walk, naming it: {err}"
        );
        let msg = err.to_string();
        assert!(msg.contains("sealed"), "the error must name the dir: {msg}");
    }

    #[test]
    fn the_cache_skip_works_when_home_is_a_symlink() {
        let (_d, r) = tmp();
        let real_home = r.join("real-home");
        fs::create_dir_all(real_home.join(".cache")).unwrap();
        let link = r.join("home-link");
        std::os::unix::fs::symlink(&real_home, &link).unwrap();
        let skips = home_skip_paths_for(&link);
        assert!(
            skips.contains(&real_home.join(".cache")),
            "the canonicalised real .cache must be in the skip list: {skips:?}"
        );
        assert!(
            !skips.contains(&link.join(".cache")),
            "the skip list must be canonicalised, not keep the symlinked path: {skips:?}"
        );
    }

    #[test]
    fn a_symlink_named_like_a_deny_is_denied_and_not_followed() {
        let (_d, r) = tmp();
        // A link literally called `.env` whose target contains more matches.
        let outside_dir = tempfile::tempdir().unwrap();
        let outside = outside_dir.path().canonicalize().unwrap();
        fs::write(outside.join(".env"), "x").unwrap();
        std::os::unix::fs::symlink(outside.join(".env"), r.join(".env")).unwrap();
        fs::create_dir_all(r.join("keep")).unwrap();
        fs::write(r.join("keep/.env"), "x").unwrap();
        let found =
            expand_name_denies(&globs(&["**/.env"]), &[r.clone()], &WalkLimits::default()).unwrap();
        // The link is denied by its own name, and the walk never followed it.
        assert_eq!(
            found,
            vec![r.join(".env"), r.join("keep/.env")],
            "the named symlink is denied; its target's contents are not walked"
        );
    }
}

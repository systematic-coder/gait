//! Depth-first walk that turns deny globs into exact paths for Landlock.
//!
//! Landlock has no name or wildcard rules, so a `**/.env` deny is enforced by
//! walking the granted trees at seal time and collecting every path the globs
//! match; the matches are then carved out like any exact deny. The walk never
//! follows symlinks and skips directories that are known to be large and free
//! of the secret shapes these globs target.

use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use gait_platform::{NativePlatform, Platform};

use crate::sandbox::ceiling::DenyGlob;

/// Default per-root cap on walked entries (`WalkLimits::default`).
pub const DEFAULT_MAX_ENTRIES: usize = 2_000_000;
/// Default per-root cap on walk duration in milliseconds (`WalkLimits::default`).
pub const DEFAULT_MAX_MILLIS: u64 = 5_000;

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

/// Directory names that are never descended into.
const SKIP_DIR_NAMES: [&str; 3] = [".git", "target", "node_modules"];

/// Paths under the home directory that are never descended into.
fn home_skip_paths() -> Vec<PathBuf> {
    match NativePlatform.home_dir() {
        Some(home) => [".cache", ".cargo", ".rustup"]
            .iter()
            .map(|d| home.join(d))
            .collect(),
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
/// directory is not walked further. Roots are deduplicated and a root inside
/// another root is not walked twice. The result is sorted and deduplicated.
pub fn expand_name_denies(
    globs: &[DenyGlob],
    roots: &[PathBuf],
    limits: &WalkLimits,
) -> Result<Vec<PathBuf>, WalkCapHit> {
    let home_skips = home_skip_paths();
    // Canonicalize where possible so "inside another root" is robust; keep the
    // original path when the root does not exist.
    let mut sorted: Vec<PathBuf> = roots.to_vec();
    sorted.sort();
    sorted.dedup();
    let mut out: Vec<PathBuf> = Vec::new();
    let mut walked: Vec<PathBuf> = Vec::new();
    for root in sorted {
        let canon = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        if walked
            .iter()
            .any(|w| canon.starts_with(w) || root.starts_with(w))
        {
            continue;
        }
        walked.push(canon.clone());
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
) -> Result<(), WalkCapHit> {
    let start = Instant::now();
    let mut entries: usize = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(_) => continue,
        };
        let mut children: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
        children.sort();
        for child in children {
            entries += 1;
            if entries > limits.max_entries {
                return Err(WalkCapHit {
                    root: root.to_path_buf(),
                    entries,
                    millis: start.elapsed().as_millis() as u64,
                });
            }
            if start.elapsed().as_millis() as u64 > limits.max_millis {
                return Err(WalkCapHit {
                    root: root.to_path_buf(),
                    entries,
                    millis: start.elapsed().as_millis() as u64,
                });
            }
            let Ok(meta) = std::fs::symlink_metadata(&child) else {
                continue;
            };
            if meta.file_type().is_symlink() {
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
        let found = expand_name_denies(
            &globs(&["**/.env"]),
            &[r.clone()],
            &WalkLimits::default(),
        )
        .unwrap();
        assert_eq!(found, vec![r.join("keep/.env")]);
    }

    #[test]
    fn a_matched_directory_is_returned_without_its_children() {
        let (_d, r) = tmp();
        fs::create_dir_all(r.join("secret/inner")).unwrap();
        fs::write(r.join("secret/inner/.env"), "x").unwrap();
        fs::write(r.join("secret/data"), "x").unwrap();
        fs::write(r.join("open.txt"), "x").unwrap();
        let found = expand_name_denies(
            &globs(&["**/secret"]),
            &[r.clone()],
            &WalkLimits::default(),
        )
        .unwrap();
        assert_eq!(found, vec![r.join("secret")]);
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
        assert_eq!(err.root, r.join("d"));
        assert_eq!(err.entries, 2);
        let msg = err.to_string();
        assert!(msg.contains("readable"), "{msg}");
    }
}
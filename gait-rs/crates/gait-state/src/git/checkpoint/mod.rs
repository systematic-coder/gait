use super::{checkpoint_git_dir, signature_or_default};
#[allow(unused_imports)]
use git2::{IndexAddOption, Oid, Repository, ResetType, Status, StatusOptions};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
#[cfg(any(test, feature = "testing"))]
use std::sync::Mutex;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckpointBoundary {
    RunBaseline {
        run: u32,
    },
    ToolResult {
        run: u32,
        turn: u32,
        step: Option<u32>,
    },
    RunFinal {
        run: u32,
    },
}

impl std::fmt::Display for CheckpointBoundary {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RunBaseline { run } => write!(formatter, "run {run} baseline"),
            Self::ToolResult {
                run,
                turn,
                step: Some(step),
            } => write!(formatter, "run {run} turn {turn} step {step} tool result"),
            Self::ToolResult {
                run,
                turn,
                step: None,
            } => write!(formatter, "run {run} turn {turn} tool result"),
            Self::RunFinal { run } => write!(formatter, "run {run} final"),
        }
    }
}

pub trait CheckpointRepo: Send + Sync {
    fn init(&self, gait_dir: &Path, session_id: &str, codebase: &Path) -> anyhow::Result<()>;
    fn checkpoint(
        &self,
        gait_dir: &Path,
        session_id: &str,
        codebase: &Path,
        boundary: CheckpointBoundary,
    ) -> anyhow::Result<String>;
    fn restore_to(
        &self,
        gait_dir: &Path,
        session_id: &str,
        codebase: &Path,
        sha: &str,
    ) -> anyhow::Result<()>;
    fn remove(&self, gait_dir: &Path, session_id: &str) -> anyhow::Result<()>;
    fn diff_between(
        &self,
        gait_dir: &Path,
        session_id: &str,
        baseline_sha: &str,
        final_sha: &str,
    ) -> anyhow::Result<Option<crate::proto::gait::log::v1::ChangeSummary>>;
}

pub struct GitCheckpointRepo;

/// True when `rel` (relative to `codebase`) is itself a nested git repo, i.e.
/// it contains a `.git` entry directly.
fn is_nested_repo(codebase: &Path, rel: &Path) -> bool {
    codebase.join(rel).join(".git").exists()
}

/// True when `rel` lies inside some nested git repo (an ancestor below
/// `codebase` contains a `.git` entry).
fn is_in_nested_repo(codebase: &Path, rel: &Path) -> bool {
    for ancestor in rel.ancestors().skip(1) {
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        if is_nested_repo(codebase, ancestor) {
            return true;
        }
    }
    false
}

/// Normalize a status entry path: trim a trailing slash so directory entries
/// resolve through `.join(".git")` correctly.
fn normalized_rel(rel: &str) -> &Path {
    let trimmed = rel.trim_end_matches('/');
    Path::new(trimmed)
}

/// Write `<shadow git dir>/info/exclude` from the codebase's own
/// `info/exclude` followed by `.git`, so the shadow honours the same
/// exclude rules as the codebase. Without a codebase repo only `.git` is
/// excluded.
fn write_exclude(codebase_repo: Option<&Repository>, git_dir: &Path) -> anyhow::Result<()> {
    let info_dir = git_dir.join("info");
    std::fs::create_dir_all(&info_dir)?;
    let mut bytes: Vec<u8> = Vec::new();
    if let Some(repo) = codebase_repo {
        let exclude = repo.commondir().join("info").join("exclude");
        match std::fs::read(&exclude) {
            Ok(raw) => bytes.extend_from_slice(&raw),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        bytes.extend_from_slice(b"\n.git\n.gait-write-*\n");
    } else {
        bytes.extend_from_slice(b".git\n.gait-write-*\n");
    }
    std::fs::write(info_dir.join("exclude"), bytes)?;
    Ok(())
}

fn kept_path(git_dir: &Path) -> PathBuf {
    git_dir.join("info").join("kept")
}

fn read_kept(git_dir: &Path) -> anyhow::Result<Vec<Vec<u8>>> {
    match std::fs::read(kept_path(git_dir)) {
        Ok(bytes) => Ok(bytes
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
            .map(|entry| entry.to_vec())
            .collect()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

fn write_kept(git_dir: &Path, kept: &[Vec<u8>]) -> anyhow::Result<()> {
    let info_dir = git_dir.join("info");
    std::fs::create_dir_all(&info_dir)?;
    let mut bytes = Vec::new();
    for entry in kept {
        bytes.extend_from_slice(entry);
        bytes.push(0);
    }
    // Write in place via a temporary file and an atomic rename: a full disk or
    // a crash must not leave `info/kept` empty or cut short, since the next
    // call would trust it and drop remembered ignored files.
    let tmp = info_dir.join("kept.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, info_dir.join("kept"))?;
    Ok(())
}

/// True when `path` equals a remembered kept path or lies under one.
fn kept_covers(kept: &[Vec<u8>], path: &Path) -> bool {
    kept.iter()
        .any(|entry| path.starts_with(Path::new(OsStr::from_bytes(entry))))
}

/// True when some remembered kept path lies strictly under `path`.
fn kept_under(kept: &[Vec<u8>], path: &Path) -> bool {
    kept.iter().any(|entry| {
        let entry = Path::new(OsStr::from_bytes(entry));
        entry != path && entry.starts_with(path)
    })
}

/// Protection rules shared by `checkpoint` and `restore_to`: a path the
/// codebase tracks is never protected; an untracked path is protected when
/// remembered in `info/kept` or ignored by the shadow right now.
struct Protection<'a> {
    codebase_index: Option<git2::Index>,
    shadow: &'a Repository,
    kept: &'a [Vec<u8>],
}

impl<'a> Protection<'a> {
    fn new(
        codebase_repo: Option<&Repository>,
        shadow: &'a Repository,
        kept: &'a [Vec<u8>],
    ) -> anyhow::Result<Self> {
        let codebase_index = match codebase_repo {
            Some(repo) => Some(repo.index()?),
            None => None,
        };
        Ok(Self {
            codebase_index,
            shadow,
            kept,
        })
    }

    fn is_tracked(&self, path: &Path) -> bool {
        self.codebase_index
            .as_ref()
            .map(|index| index.get_path(path, 0).is_some())
            .unwrap_or(false)
    }

    fn is_protected(&self, path: &Path) -> anyhow::Result<bool> {
        if self.is_tracked(path) {
            return Ok(false);
        }
        if kept_covers(self.kept, path) {
            return Ok(true);
        }
        Ok(self.shadow.is_path_ignored(path)?)
    }
}

/// Remove every index entry that is protected; returns the removed paths.
fn drop_protected(
    index: &mut git2::Index,
    protection: &Protection,
) -> anyhow::Result<Vec<Vec<u8>>> {
    let paths: Vec<Vec<u8>> = index
        .iter()
        .filter(|entry| {
            protection
                .is_protected(Path::new(OsStr::from_bytes(&entry.path)))
                .unwrap_or(true)
        })
        .map(|entry| entry.path.clone())
        .collect();
    let mut removed = Vec::with_capacity(paths.len());
    for path in paths {
        let rel = Path::new(OsStr::from_bytes(&path));
        index.remove_path(rel)?;
        removed.push(path);
    }
    Ok(removed)
}

/// Add `dropped` and every currently ignored path to `info/kept`, writing
/// the file only when the list changes.
fn record_kept(
    git_dir: &Path,
    shadow: &Repository,
    kept: &mut Vec<Vec<u8>>,
    dropped: Vec<Vec<u8>>,
) -> anyhow::Result<()> {
    let mut next: Vec<Vec<u8>> = kept.clone();
    next.extend(dropped);
    let mut options = StatusOptions::new();
    options
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_ignored(true);
    let statuses = shadow.statuses(Some(&mut options))?;
    for entry in statuses.iter() {
        if entry.status().contains(Status::IGNORED) {
            // `path()` is None for a non-UTF-8 name; the raw bytes must be
            // remembered so undo never touches such an ignored file.
            let mut bytes = entry.path_bytes().to_vec();
            while bytes.last() == Some(&b'/') {
                bytes.pop();
            }
            next.push(bytes);
        }
    }
    next.sort();
    next.dedup();
    let mut current = kept.clone();
    current.sort();
    current.dedup();
    if next != current {
        write_kept(git_dir, &next)?;
        *kept = next;
    } else {
        *kept = current;
    }
    Ok(())
}

fn tracked_paths_to_add(
    codebase: &Path,
    protection: &Protection,
    shadow_index: &git2::Index,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let Some(codebase_index) = protection.codebase_index.as_ref() else {
        return paths;
    };
    for entry in codebase_index.iter() {
        if entry.mode == 0o160000 {
            continue;
        }
        let rel = Path::new(OsStr::from_bytes(&entry.path));
        if shadow_index.get_path(rel, 0).is_some() || is_in_nested_repo(codebase, rel) {
            continue;
        }
        // `symlink_metadata` follows symlinked parent folders, so a tracked
        // file behind a symlinked folder would pull in a file outside the
        // codebase. Skip the path when any of its parent folders under the
        // codebase is itself a symlink.
        let mut behind_symlink = false;
        for ancestor in rel.ancestors().skip(1) {
            if ancestor.as_os_str().is_empty() {
                continue;
            }
            match std::fs::symlink_metadata(codebase.join(ancestor)) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    behind_symlink = true;
                    break;
                }
                Ok(_) => {}
                Err(_) => {
                    behind_symlink = true;
                    break;
                }
            }
        }
        if behind_symlink {
            continue;
        }
        match std::fs::symlink_metadata(codebase.join(rel)) {
            Ok(meta) if meta.is_file() || meta.file_type().is_symlink() => {
                paths.push(rel.to_path_buf());
            }
            _ => {}
        }
    }
    paths
}

impl CheckpointRepo for GitCheckpointRepo {
    fn init(&self, gait_dir: &Path, session_id: &str, codebase: &Path) -> anyhow::Result<()> {
        let cb = Repository::open(codebase).ok(); // None for non-git — shadow still created
        let git_dir = checkpoint_git_dir(gait_dir, session_id);
        if git_dir.join("HEAD").exists() {
            return Ok(());
        }
        std::fs::create_dir_all(&git_dir)?;
        let shadow = Repository::init_bare(&git_dir)?;
        if let Some(ref cb) = cb {
            let git_path = cb.path();
            let cb_objects_raw = {
                let commondir_file = git_path.join("commondir");
                if commondir_file.exists() {
                    let rel = std::fs::read_to_string(&commondir_file).unwrap_or_default();
                    git_path.join(rel.trim()).join("objects")
                } else {
                    git_path.join("objects")
                }
            };
            let cb_objects = std::fs::canonicalize(&cb_objects_raw).unwrap_or(cb_objects_raw);
            let info_dir = git_dir.join("objects").join("info");
            std::fs::create_dir_all(&info_dir)?;
            std::fs::write(
                info_dir.join("alternates"),
                format!("{}\n", cb_objects.display()),
            )?;
        }
        if let Some(ref cb) = cb {
            if let Ok(head) = cb.head() {
                if let Ok(commit) = head.peel_to_commit() {
                    shadow.reference("refs/heads/rewind", commit.id(), true, "init checkpoint")?;
                    shadow.set_head("refs/heads/rewind")?;
                }
            }
        }
        Ok(())
    }

    fn checkpoint(
        &self,
        gait_dir: &Path,
        session_id: &str,
        codebase: &Path,
        boundary: CheckpointBoundary,
    ) -> anyhow::Result<String> {
        let git_dir = checkpoint_git_dir(gait_dir, session_id);
        if !git_dir.join("HEAD").exists() {
            return Ok(String::new()); // no shadow (non-git codebase) — checkpoint unavailable
        }

        let codebase_repo = Repository::open(codebase).ok();
        write_exclude(codebase_repo.as_ref(), &git_dir)?;
        let shadow = Repository::open_bare(&git_dir)?;
        shadow.set_workdir(codebase, false)?;

        let mut kept = read_kept(&git_dir)?;
        let kept_snapshot = kept.clone();
        let mut index = shadow.index()?;
        let protection = Protection::new(codebase_repo.as_ref(), &shadow, &kept)?;
        // Equivalent of `git add -A`, but skip nested git repos (linked worktrees
        // and submodules). libgit2 validates directory paths as gitlink entries
        // before consulting gitignore rules, so a directory containing a `.git`
        // file would cause "invalid path" errors without this callback guard.
        // Untracked paths remembered in `info/kept` are skipped too.
        index.add_all(
            ["."].iter(),
            IndexAddOption::DEFAULT,
            Some(&mut |path: &std::path::Path, _: &[u8]| -> i32 {
                if is_nested_repo(codebase, path)
                    || (kept_covers(&kept_snapshot, path) && !protection.is_tracked(path))
                {
                    1
                } else {
                    0
                }
            }),
        )?;
        for rel in tracked_paths_to_add(codebase, &protection, &index) {
            if let Err(err) = index.add_path(&rel) {
                crate::err_line!(
                    "[gait] warning: could not add tracked path {} to the shadow index: {err}",
                    rel.display()
                );
            }
        }
        let dropped = drop_protected(&mut index, &protection)?;
        index.write()?;
        record_kept(&git_dir, &shadow, &mut kept, dropped)?;
        let tree_id = index.write_tree()?;

        // Clean check: if the tree matches HEAD's tree, make no new commit.
        let parent = shadow.head().ok().and_then(|h| h.peel_to_commit().ok());
        if let Some(ref p) = parent {
            if p.tree_id() == tree_id {
                return Ok(p.id().to_string());
            }
        }

        let tree = shadow.find_tree(tree_id)?;
        let sig = signature_or_default(&shadow)?;
        let msg = format!("checkpoint({session_id}): {boundary}");
        let parents: Vec<&git2::Commit> = parent.iter().collect();
        let oid = shadow.commit(Some("HEAD"), &sig, &sig, &msg, &tree, &parents)?;
        Ok(oid.to_string())
    }
    fn restore_to(
        &self,
        gait_dir: &Path,
        session_id: &str,
        codebase: &Path,
        sha: &str,
    ) -> anyhow::Result<()> {
        let git_dir = checkpoint_git_dir(gait_dir, session_id);
        let codebase_repo = Repository::open(codebase).ok();
        write_exclude(codebase_repo.as_ref(), &git_dir)?;
        let shadow = Repository::open_bare(&git_dir)?;
        shadow.set_workdir(codebase, false)?;

        let mut kept = read_kept(&git_dir)?;
        let target = shadow.find_commit(Oid::from_str(sha)?)?;
        let sig = signature_or_default(&shadow)?;

        // Empty the shadow index of protected entries first, so the working
        // tree's protected files are no longer tracked and a hard reset leaves
        // them alone.
        let mut shadow_index = shadow.index()?;
        let dropped = {
            let protection = Protection::new(codebase_repo.as_ref(), &shadow, &kept)?;
            drop_protected(&mut shadow_index, &protection)?
        };
        shadow_index.write()?;
        record_kept(&git_dir, &shadow, &mut kept, dropped)?;

        let tree_id = shadow_index.write_tree()?;
        let parent = shadow.head().ok().and_then(|h| h.peel_to_commit().ok());
        if parent.as_ref().map(|p| p.tree_id()) != Some(tree_id) {
            let tree = shadow.find_tree(tree_id)?;
            let msg = format!("checkpoint({session_id}): before undo to {sha}");
            let parents: Vec<&git2::Commit> = parent.iter().collect();
            shadow.commit(Some("HEAD"), &sig, &sig, &msg, &tree, &parents)?;
        }

        // The target commit's tree may itself hold protected entries; strip
        // them and synthesize a commit for the reset when anything goes.
        let mut target_index = git2::Index::new()?;
        target_index.read_tree(&target.tree()?)?;
        let mut strip = {
            let protection = Protection::new(codebase_repo.as_ref(), &shadow, &kept)?;
            let mut paths = drop_protected(&mut target_index, &protection)?;
            for entry in target_index.iter() {
                let rel = Path::new(OsStr::from_bytes(&entry.path));
                if !protection.is_tracked(rel) && kept_under(&kept, rel) {
                    paths.push(entry.path.clone());
                }
            }
            paths
        };
        strip.sort();
        strip.dedup();
        let target_oid = if strip.is_empty() {
            target.id()
        } else {
            for path in &strip {
                target_index.remove_path(Path::new(OsStr::from_bytes(path)))?;
            }
            let tree = shadow.find_tree(target_index.write_tree_to(&shadow)?)?;
            let msg = format!("checkpoint({session_id}): undo to {sha}");
            shadow.commit(None, &sig, &sig, &msg, &tree, &[&target])?
        };

        let obj = shadow.find_object(target_oid, None)?;
        shadow.reset(&obj, ResetType::Hard, None)?;

        // reset --hard does not remove untracked files. Delete anything the
        // working tree now reports as new so the codebase matches the snapshot
        // exactly.
        let mut so = StatusOptions::new();
        so.include_untracked(true)
            .recurse_untracked_dirs(true)
            .include_ignored(false);
        let statuses = shadow.statuses(Some(&mut so))?;
        for e in statuses.iter() {
            if e.status().contains(Status::WT_NEW) {
                if let Some(rel) = e.path() {
                    let rel_path = normalized_rel(rel);
                    if is_nested_repo(codebase, rel_path) || is_in_nested_repo(codebase, rel_path) {
                        continue;
                    }
                    if kept_covers(&kept, rel_path) {
                        continue;
                    }
                    let abs = codebase.join(rel);
                    let removed = if abs.is_dir() {
                        std::fs::remove_dir_all(&abs)
                    } else {
                        std::fs::remove_file(&abs)
                    };
                    if let Err(err) = removed {
                        if err.kind() != std::io::ErrorKind::NotFound {
                            crate::err_line!(
                                "[gait] warning: could not remove {}: {err}",
                                abs.display()
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }
    fn remove(&self, gait_dir: &Path, session_id: &str) -> anyhow::Result<()> {
        let git_dir = checkpoint_git_dir(gait_dir, session_id);
        if git_dir.exists() {
            std::fs::remove_dir_all(&git_dir)?;
        }
        Ok(())
    }
    fn diff_between(
        &self,
        gait_dir: &Path,
        session_id: &str,
        baseline_sha: &str,
        final_sha: &str,
    ) -> anyhow::Result<Option<crate::proto::gait::log::v1::ChangeSummary>> {
        use crate::proto::gait::log::v1::{ChangeSummary, FileChange};
        let git_dir = checkpoint_git_dir(gait_dir, session_id);
        if !git_dir.join("HEAD").exists() {
            return Ok(None);
        }
        let shadow = Repository::open_bare(&git_dir)?;
        let baseline = shadow.find_commit(Oid::from_str(baseline_sha)?)?;
        let final_commit = shadow.find_commit(Oid::from_str(final_sha)?)?;
        let baseline_tree = baseline.tree()?;
        let final_tree = final_commit.tree()?;
        let mut diff = shadow.diff_tree_to_tree(Some(&baseline_tree), Some(&final_tree), None)?;
        let mut find = git2::DiffFindOptions::new();
        find.renames(true).copies(true).copies_from_unmodified(true);
        diff.find_similar(Some(&mut find))?;

        let (mut added, mut modified, mut removed) = (Vec::new(), Vec::new(), Vec::new());
        let mut totals = Some((0u64, 0u64));
        for (index, delta) in diff.deltas().enumerate() {
            let path = match delta.status() {
                git2::Delta::Deleted => delta.old_file().path(),
                _ => delta.new_file().path().or_else(|| delta.old_file().path()),
            }
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();

            let counts = match git2::Patch::from_diff(&diff, index)? {
                Some(patch) if !delta.flags().contains(git2::DiffFlags::BINARY) => {
                    let (_, additions, deletions) = patch.line_stats()?;
                    Some((additions as u64, deletions as u64))
                }
                _ => None,
            };
            if let Some((file_added, file_removed)) = counts {
                if let Some((total_added, total_removed)) = totals.as_mut() {
                    *total_added += file_added;
                    *total_removed += file_removed;
                }
            } else {
                totals = None;
            }

            let change = FileChange {
                path,
                added_lines: counts.map(|value| value.0),
                removed_lines: counts.map(|value| value.1),
            };
            match delta.status() {
                git2::Delta::Added | git2::Delta::Copied => added.push(change),
                git2::Delta::Deleted => removed.push(change),
                _ => modified.push(change),
            }
        }
        for changes in [&mut added, &mut modified, &mut removed] {
            changes.sort_by(|left, right| left.path.cmp(&right.path));
        }
        let file_count = (added.len() + modified.len() + removed.len()) as u32;
        let (added_lines, removed_lines) = totals
            .map(|(added, removed)| (Some(added), Some(removed)))
            .unwrap_or((None, None));
        Ok(Some(ChangeSummary {
            added,
            modified,
            removed,
            file_count,
            added_lines,
            removed_lines,
        }))
    }
}

#[cfg(any(test, feature = "testing"))]
#[derive(Default)]
struct MockState {
    init_calls: Vec<String>,
    checkpoint_calls: Vec<(String, CheckpointBoundary)>,
    restore_calls: Vec<(String, String)>,
    remove_calls: Vec<String>,
    checkpoint_error: Option<String>,
    next_sha: u32,
}

/// In-memory CheckpointRepo for orchestration tests. Records calls, no filesystem.
#[cfg(any(test, feature = "testing"))]
pub struct MockCheckpointRepo {
    state: Mutex<MockState>,
}
#[cfg(any(test, feature = "testing"))]
impl MockCheckpointRepo {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(MockState::default()),
        }
    }
    pub fn inject_checkpoint_error(&self, msg: &str) {
        self.state
            .lock()
            .expect("mock mutex never poisoned")
            .checkpoint_error = Some(msg.to_string());
    }
    pub fn init_calls(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("mock mutex never poisoned")
            .init_calls
            .clone()
    }
    pub fn checkpoint_calls(&self) -> Vec<(String, CheckpointBoundary)> {
        self.state
            .lock()
            .expect("mock mutex never poisoned")
            .checkpoint_calls
            .clone()
    }
    pub fn restore_calls(&self) -> Vec<(String, String)> {
        self.state
            .lock()
            .expect("mock mutex never poisoned")
            .restore_calls
            .clone()
    }
    pub fn remove_calls(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("mock mutex never poisoned")
            .remove_calls
            .clone()
    }
}
#[cfg(any(test, feature = "testing"))]
impl Default for MockCheckpointRepo {
    fn default() -> Self {
        Self::new()
    }
}
#[cfg(any(test, feature = "testing"))]
impl CheckpointRepo for MockCheckpointRepo {
    fn init(&self, _ws: &Path, session_id: &str, _cb: &Path) -> anyhow::Result<()> {
        self.state
            .lock()
            .expect("mock mutex never poisoned")
            .init_calls
            .push(session_id.to_string());
        Ok(())
    }
    fn checkpoint(
        &self,
        _ws: &Path,
        session_id: &str,
        _cb: &Path,
        boundary: CheckpointBoundary,
    ) -> anyhow::Result<String> {
        let mut s = self.state.lock().expect("mock mutex never poisoned");
        s.checkpoint_calls.push((session_id.to_string(), boundary));
        if let Some(msg) = s.checkpoint_error.clone() {
            return Err(anyhow::anyhow!(msg));
        }
        s.next_sha += 1;
        Ok(format!("mock-sha-{}", s.next_sha))
    }
    fn restore_to(
        &self,
        _ws: &Path,
        session_id: &str,
        _cb: &Path,
        sha: &str,
    ) -> anyhow::Result<()> {
        self.state
            .lock()
            .expect("mock mutex never poisoned")
            .restore_calls
            .push((session_id.to_string(), sha.to_string()));
        Ok(())
    }
    fn remove(&self, _ws: &Path, session_id: &str) -> anyhow::Result<()> {
        self.state
            .lock()
            .expect("mock mutex never poisoned")
            .remove_calls
            .push(session_id.to_string());
        Ok(())
    }
    fn diff_between(
        &self,
        _ws: &Path,
        _session_id: &str,
        _baseline_sha: &str,
        _final_sha: &str,
    ) -> anyhow::Result<Option<crate::proto::gait::log::v1::ChangeSummary>> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests;

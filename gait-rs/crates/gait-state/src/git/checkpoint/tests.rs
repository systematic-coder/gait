use super::*;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use tempfile::TempDir;

fn checkpoint_boundary(run: u32) -> CheckpointBoundary {
    CheckpointBoundary::RunFinal { run }
}

/// True when the snapshot commit `sha` in the shadow repo holds `path`.
fn shadow_has_path(ws: &Path, id: &str, sha: &str, path: &str) -> bool {
    let shadow = Repository::open_bare(checkpoint_git_dir(ws, id)).unwrap();
    let commit = shadow.find_commit(Oid::from_str(sha).unwrap()).unwrap();
    let tree = commit.tree().unwrap();
    tree.get_path(Path::new(path)).is_ok()
}

/// A gait_dir with sessions/<id>/ present, plus a separate codebase repo
/// with one commit. Returns (workspace_tmp, codebase_tmp, session_id).
fn fixture() -> (TempDir, TempDir, String) {
    let ws = TempDir::new().unwrap();
    let session_id = "stest001".to_string();
    std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), &session_id)).unwrap();

    let cb = TempDir::new().unwrap();
    let repo = Repository::init(cb.path()).unwrap();
    let mut cfg = repo.config().unwrap();
    cfg.set_str("user.email", "t@t.com").unwrap();
    cfg.set_str("user.name", "T").unwrap();
    std::fs::write(cb.path().join("a.txt"), "one\n").unwrap();
    let mut idx = repo.index().unwrap();
    idx.add_path(Path::new("a.txt")).unwrap();
    idx.write().unwrap();
    let tree = repo.find_tree(idx.write_tree().unwrap()).unwrap();
    let sig = repo.signature().unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
        .unwrap();

    (ws, cb, session_id)
}

#[test]
fn init_creates_shadow_db_with_alternates() {
    let (ws, cb, id) = fixture();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();

    let git_dir = checkpoint_git_dir(ws.path(), &id);
    assert!(git_dir.join("HEAD").exists(), "shadow HEAD missing");
    let alt = git_dir.join("objects").join("info").join("alternates");
    assert!(alt.exists(), "alternates file missing");
    let content = std::fs::read_to_string(&alt).unwrap();
    assert!(
        content.contains(".git/objects"),
        "alternates should point at codebase objects"
    );
    assert!(
        std::path::Path::new(content.trim()).is_absolute(),
        "alternates entry must be absolute, got: {content}"
    );
}

#[test]
fn init_does_not_write_codebase_git() {
    let (ws, cb, id) = fixture();
    let before = Repository::open(cb.path())
        .unwrap()
        .head()
        .unwrap()
        .peel_to_commit()
        .unwrap()
        .id();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    let after = Repository::open(cb.path())
        .unwrap()
        .head()
        .unwrap()
        .peel_to_commit()
        .unwrap()
        .id();
    assert_eq!(before, after, "codebase HEAD must be untouched");
}

#[test]
fn init_idempotent() {
    let (ws, cb, id) = fixture();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap(); // must not error
}

#[test]
fn init_creates_shadow_for_non_git_codebase() {
    let ws = TempDir::new().unwrap();
    let id = "snogit".to_string();
    std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), &id)).unwrap();
    let cb = TempDir::new().unwrap(); // not a git repo
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    assert!(checkpoint_git_dir(ws.path(), &id).join("HEAD").exists());
}

#[test]
fn checkpoint_after_edit_returns_fresh_sha() {
    let (ws, cb, id) = fixture();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    std::fs::write(cb.path().join("a.txt"), "two\n").unwrap();
    let sha = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();
    assert_eq!(sha.len(), 40);
}

#[test]
fn checkpoint_no_change_returns_same_sha() {
    let (ws, cb, id) = fixture();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    std::fs::write(cb.path().join("a.txt"), "two\n").unwrap();
    let first = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();
    let second = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(2))
        .unwrap();
    assert_eq!(first, second, "no change -> no new commit");
}

#[test]
fn checkpoint_captures_shell_style_changes_and_ignores_dotgit() {
    let (ws, cb, id) = fixture();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    std::fs::write(cb.path().join("created.txt"), "x\n").unwrap();
    std::fs::remove_file(cb.path().join("a.txt")).unwrap();
    let sha = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();

    let git_dir = checkpoint_git_dir(ws.path(), &id);
    let shadow = Repository::open_bare(&git_dir).unwrap();
    let oid = Oid::from_str(&sha).unwrap();
    let tree = shadow.find_commit(oid).unwrap().tree().unwrap();
    assert!(
        tree.get_name("created.txt").is_some(),
        "created file should be captured"
    );
    assert!(
        tree.get_name("a.txt").is_none(),
        "deleted file should be gone"
    );
    assert!(
        tree.get_name(".git").is_none(),
        "codebase .git must never be tracked"
    );
}

#[test]
fn checkpoint_works_without_codebase_git() {
    let ws = TempDir::new().unwrap();
    let id = "snogit2".to_string();
    std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), &id)).unwrap();
    let cb = TempDir::new().unwrap();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    std::fs::write(cb.path().join("a.txt"), "v1\n").unwrap();
    let sha = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();
    assert_eq!(sha.len(), 40);
}

#[test]
fn checkpoint_and_diff_work_for_non_git_codebase() {
    let ws = TempDir::new().unwrap();
    let id = "snogit3".to_string();
    std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), &id)).unwrap();
    let cb = TempDir::new().unwrap(); // NOT a git repo
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    assert!(checkpoint_git_dir(ws.path(), &id).join("HEAD").exists());
    let baseline = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(0))
        .unwrap();
    std::fs::write(cb.path().join("f.txt"), "v1\n").unwrap();
    let final_sha = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();
    assert_eq!(final_sha.len(), 40);
    let ch = GitCheckpointRepo
        .diff_between(ws.path(), &id, &baseline, &final_sha)
        .unwrap()
        .unwrap();
    assert_eq!(ch.added[0].path, "f.txt");
    assert_eq!(ch.added[0].added_lines, Some(1));
    assert_eq!(ch.file_count, 1);
}

#[test]
fn baseline_captures_dirty_start_and_unchanged_run_has_empty_diff() {
    let (ws, cb, id) = fixture();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    std::fs::write(cb.path().join("a.txt"), "dirty before run\n").unwrap();
    let baseline = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(0))
        .unwrap();
    let final_sha = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();
    assert_eq!(baseline, final_sha);
    let summary = GitCheckpointRepo
        .diff_between(ws.path(), &id, &baseline, &final_sha)
        .unwrap()
        .unwrap();
    assert_eq!(summary.file_count, 0);
    assert!(summary.added.is_empty() && summary.modified.is_empty() && summary.removed.is_empty());
}

#[test]
fn baseline_to_final_reports_delete_and_rename_deterministically() {
    let (ws, cb, id) = fixture();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    std::fs::write(cb.path().join("delete.txt"), "gone\n").unwrap();
    std::fs::write(cb.path().join("rename-old.txt"), "same content\n").unwrap();
    let baseline = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(0))
        .unwrap();
    std::fs::remove_file(cb.path().join("delete.txt")).unwrap();
    std::fs::rename(
        cb.path().join("rename-old.txt"),
        cb.path().join("rename-new.txt"),
    )
    .unwrap();
    let final_sha = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();
    let summary = GitCheckpointRepo
        .diff_between(ws.path(), &id, &baseline, &final_sha)
        .unwrap()
        .unwrap();
    assert_eq!(summary.file_count, 2);
    assert_eq!(summary.removed[0].path, "delete.txt");
    assert_eq!(summary.modified[0].path, "rename-new.txt");
}

#[test]
fn binary_change_keeps_file_identity_but_omits_unreliable_line_totals() {
    let (ws, cb, id) = fixture();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    std::fs::write(cb.path().join("blob.bin"), [0, 159, 146, 150]).unwrap();
    let baseline = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(0))
        .unwrap();
    std::fs::write(cb.path().join("blob.bin"), [0, 159, 146, 151]).unwrap();
    let final_sha = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();
    let summary = GitCheckpointRepo
        .diff_between(ws.path(), &id, &baseline, &final_sha)
        .unwrap()
        .unwrap();
    assert_eq!(summary.modified[0].path, "blob.bin");
    assert_eq!(summary.modified[0].added_lines, None);
    assert_eq!(summary.added_lines, None);
    assert_eq!(summary.removed_lines, None);
}

#[test]
fn restore_to_restores_file_content() {
    let (ws, cb, id) = fixture();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    std::fs::write(cb.path().join("a.txt"), "v1\n").unwrap();
    let cp1 = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();
    std::fs::write(cb.path().join("a.txt"), "v2\n").unwrap();
    GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(2))
        .unwrap();

    GitCheckpointRepo
        .restore_to(ws.path(), &id, cb.path(), &cp1)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(cb.path().join("a.txt")).unwrap(),
        "v1\n"
    );
}

#[test]
fn restore_to_removes_files_created_after_checkpoint() {
    let (ws, cb, id) = fixture();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    let cp1 = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();
    std::fs::write(cb.path().join("new.txt"), "later\n").unwrap();
    GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(2))
        .unwrap();

    GitCheckpointRepo
        .restore_to(ws.path(), &id, cb.path(), &cp1)
        .unwrap();
    assert!(
        !cb.path().join("new.txt").exists(),
        "post-checkpoint file should be removed"
    );
}

#[test]
fn restore_to_does_not_touch_codebase_git() {
    let (ws, cb, id) = fixture();
    let before = Repository::open(cb.path())
        .unwrap()
        .head()
        .unwrap()
        .peel_to_commit()
        .unwrap()
        .id();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    std::fs::write(cb.path().join("a.txt"), "v2\n").unwrap();
    let cp1 = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();
    GitCheckpointRepo
        .restore_to(ws.path(), &id, cb.path(), &cp1)
        .unwrap();
    let after = Repository::open(cb.path())
        .unwrap()
        .head()
        .unwrap()
        .peel_to_commit()
        .unwrap()
        .id();
    assert_eq!(before, after, "user's real git HEAD must be unchanged");
}

#[test]
fn restore_to_leaves_a_nested_git_repo_untouched() {
    let (ws, cb, id) = fixture();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    let nested = cb.path().join("nested");
    Repository::init(&nested).unwrap();
    std::fs::write(nested.join("inner.txt"), "inner\n").unwrap();
    std::fs::write(nested.join(".git").join("marker"), "m\n").unwrap();
    let baseline_sha = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();

    std::fs::write(cb.path().join("created_later.txt"), "later\n").unwrap();
    std::fs::write(nested.join("later.txt"), "later\n").unwrap();

    GitCheckpointRepo
        .restore_to(ws.path(), &id, cb.path(), &baseline_sha)
        .unwrap();

    assert!(
        !cb.path().join("created_later.txt").exists(),
        "undo must still remove files created after the checkpoint"
    );
    assert!(
        nested.join("inner.txt").exists()
            && std::fs::read_to_string(nested.join("inner.txt")).unwrap() == "inner\n",
        "undo must not delete or alter files in a nested git repo"
    );
    assert!(
        nested.join("later.txt").exists(),
        "undo must not delete untracked files in a nested git repo"
    );
    assert!(
        nested.join(".git").join("marker").exists(),
        "undo must not delete or alter a nested git repo internals"
    );
    assert!(
        nested.join(".git").is_dir(),
        "undo must not delete or alter a nested git repo directory"
    );
}

#[test]
fn remove_deletes_shadow_db() {
    let (ws, cb, id) = fixture();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    assert!(checkpoint_git_dir(ws.path(), &id).exists());
    GitCheckpointRepo.remove(ws.path(), &id).unwrap();
    assert!(!checkpoint_git_dir(ws.path(), &id).exists());
}

#[test]
fn remove_leaves_codebase_intact() {
    let (ws, cb, id) = fixture();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    GitCheckpointRepo.remove(ws.path(), &id).unwrap();
    assert!(
        cb.path().join("a.txt").exists(),
        "codebase files must remain"
    );
}

#[test]
fn remove_safe_when_absent() {
    let ws = TempDir::new().unwrap();
    GitCheckpointRepo
        .remove(ws.path(), "never-existed")
        .unwrap(); // must not error
}

/// Write `rules` into the codebase repo's `info/exclude`.
fn set_exclude(cb: &Path, rules: &str) {
    let repo = Repository::open(cb).unwrap();
    let info = repo.commondir().join("info");
    std::fs::create_dir_all(&info).unwrap();
    std::fs::write(info.join("exclude"), rules).unwrap();
}

#[test]
fn checkpoint_honours_the_codebase_exclude_file() {
    let (ws, cb, id) = fixture();
    set_exclude(cb.path(), ".lane-plan/\n");
    std::fs::create_dir_all(cb.path().join(".lane-plan")).unwrap();
    std::fs::write(cb.path().join(".lane-plan/log"), "x\n").unwrap();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    let sha = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();
    assert!(
        !shadow_has_path(ws.path(), &id, &sha, ".lane-plan"),
        "a folder matched by the codebase exclude file must not be snapshotted"
    );
    assert!(!shadow_has_path(ws.path(), &id, &sha, ".lane-plan/log"));
}

#[test]
fn checkpoint_honours_the_exclude_file_in_a_linked_worktree() {
    use git2::WorktreeAddOptions;
    let ws = TempDir::new().unwrap();
    let id = "swt002".to_string();
    std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), &id)).unwrap();

    let main = TempDir::new().unwrap();
    let repo = Repository::init(main.path()).unwrap();
    {
        let mut c = repo.config().unwrap();
        c.set_str("user.email", "t@t.com").unwrap();
        c.set_str("user.name", "T").unwrap();
    }
    std::fs::write(main.path().join("a.txt"), "one\n").unwrap();
    let mut idx = repo.index().unwrap();
    idx.add_path(Path::new("a.txt")).unwrap();
    idx.write().unwrap();
    let tree = repo.find_tree(idx.write_tree().unwrap()).unwrap();
    let sig = repo.signature().unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
        .unwrap();

    let wt_dir = TempDir::new().unwrap();
    let wt_path = wt_dir.path().join("wt");
    repo.worktree("wt", &wt_path, Some(&WorktreeAddOptions::new()))
        .unwrap();

    let main_info = main.path().join(".git").join("info");
    std::fs::create_dir_all(&main_info).unwrap();
    std::fs::write(main_info.join("exclude"), ".lane-plan/\n").unwrap();

    GitCheckpointRepo.init(ws.path(), &id, &wt_path).unwrap();
    std::fs::create_dir_all(wt_path.join(".lane-plan")).unwrap();
    std::fs::write(wt_path.join(".lane-plan/log"), "x\n").unwrap();
    let sha = GitCheckpointRepo
        .checkpoint(ws.path(), &id, &wt_path, checkpoint_boundary(1))
        .unwrap();
    assert!(
        !shadow_has_path(ws.path(), &id, &sha, ".lane-plan"),
        "the shared exclude file must be honoured from a linked worktree"
    );
    assert!(!shadow_has_path(ws.path(), &id, &sha, ".lane-plan/log"));
}

#[test]
fn undo_leaves_files_a_snapshot_held_before_they_were_excluded() {
    let (ws, cb, id) = fixture();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    let cp0 = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(0))
        .unwrap();
    std::fs::create_dir_all(cb.path().join(".lane-plan")).unwrap();
    std::fs::write(cb.path().join(".lane-plan/log"), "old\n").unwrap();
    let cp1 = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();
    assert!(shadow_has_path(ws.path(), &id, &cp1, ".lane-plan/log"));

    set_exclude(cb.path(), ".lane-plan/\n");
    std::fs::write(cb.path().join(".lane-plan/log"), "new\n").unwrap();

    GitCheckpointRepo
        .restore_to(ws.path(), &id, cb.path(), &cp1)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(cb.path().join(".lane-plan/log")).unwrap(),
        "new\n",
        "undo must not overwrite an excluded file with the snapshot's content"
    );

    GitCheckpointRepo
        .restore_to(ws.path(), &id, cb.path(), &cp0)
        .unwrap();
    assert!(
        cb.path().join(".lane-plan/log").exists(),
        "undo must not delete an excluded file the snapshot held"
    );
    assert_eq!(
        std::fs::read_to_string(cb.path().join(".lane-plan/log")).unwrap(),
        "new\n"
    );

    let sha = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(2))
        .unwrap();
    assert!(
        !shadow_has_path(ws.path(), &id, &sha, ".lane-plan"),
        "a checkpoint after the rule must not hold the excluded folder again"
    );

    // A snapshot's file `d` must not be written over the folder `d/` holding
    // a remembered ignored file.
    std::fs::write(cb.path().join("d"), "file\n").unwrap();
    let cp_file = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(3))
        .unwrap();
    assert!(shadow_has_path(ws.path(), &id, &cp_file, "d"));
    std::fs::remove_file(cb.path().join("d")).unwrap();
    std::fs::create_dir_all(cb.path().join("d")).unwrap();
    std::fs::write(cb.path().join("d/.env"), "E\n").unwrap();
    std::fs::write(cb.path().join(".gitignore"), ".env\n").unwrap();

    GitCheckpointRepo
        .restore_to(ws.path(), &id, cb.path(), &cp_file)
        .unwrap();
    assert!(
        cb.path().join("d").is_dir(),
        "a snapshot's file must not replace a folder holding an ignored file"
    );
    assert_eq!(
        std::fs::read_to_string(cb.path().join("d/.env")).unwrap(),
        "E\n"
    );
}

#[test]
fn checkpoint_keeps_a_tracked_file_that_matches_the_exclude_file() {
    let (ws, cb, id) = fixture();
    set_exclude(cb.path(), "a.txt\n");
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    std::fs::write(cb.path().join("a.txt"), "v1\n").unwrap();
    let cp1 = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();
    std::fs::write(cb.path().join("a.txt"), "v2\n").unwrap();
    GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(2))
        .unwrap();
    GitCheckpointRepo
        .restore_to(ws.path(), &id, cb.path(), &cp1)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(cb.path().join("a.txt")).unwrap(),
        "v1\n",
        "a codebase-tracked file is always snapshotted, even when the exclude file matches it"
    );
}

#[test]
fn checkpoint_refreshes_a_kept_path_the_codebase_tracks() {
    let (ws, cb, id) = fixture();
    std::fs::write(cb.path().join(".gitignore"), "b.txt\n").unwrap();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    std::fs::write(cb.path().join("b.txt"), "v1\n").unwrap();
    let cp1 = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();
    assert!(!shadow_has_path(ws.path(), &id, &cp1, "b.txt"));

    // Force-add b.txt to the codebase index while it stays in `info/kept`,
    // snapshot it once, then change it again.
    let repo = Repository::open(cb.path()).unwrap();
    let mut idx = repo.index().unwrap();
    idx.add_path(Path::new("b.txt")).unwrap();
    idx.write().unwrap();
    std::fs::write(cb.path().join("b.txt"), "v2\n").unwrap();
    let cp2 = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(2))
        .unwrap();
    assert!(shadow_has_path(ws.path(), &id, &cp2, "b.txt"));

    std::fs::write(cb.path().join("b.txt"), "v3\n").unwrap();
    let cp3 = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(3))
        .unwrap();
    let shadow = Repository::open_bare(checkpoint_git_dir(ws.path(), &id)).unwrap();
    let tree = shadow
        .find_commit(Oid::from_str(&cp3).unwrap())
        .unwrap()
        .tree()
        .unwrap();
    let entry = tree.get_path(Path::new("b.txt")).unwrap();
    let blob = shadow.find_blob(entry.id()).unwrap();
    assert_eq!(
        blob.content(),
        b"v3\n",
        "a kept path the codebase tracks must be refreshed in every snapshot"
    );
}

#[test]
fn undo_twice_keeps_a_file_ignored_only_until_the_first_undo() {
    let (ws, cb, id) = fixture();
    std::fs::write(cb.path().join(".gitignore"), "target/\n").unwrap();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    let cp0 = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(0))
        .unwrap();
    std::fs::write(cb.path().join(".gitignore"), "target/\n.env\nsecrets/\n").unwrap();
    std::fs::write(cb.path().join(".env"), "E\n").unwrap();
    std::fs::create_dir_all(cb.path().join("secrets")).unwrap();
    std::fs::write(cb.path().join("secrets/k"), "K\n").unwrap();

    for _ in 0..2 {
        GitCheckpointRepo
            .restore_to(ws.path(), &id, cb.path(), &cp0)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(cb.path().join(".env")).unwrap(),
            "E\n",
            "an ignored file must keep its content"
        );
        assert_eq!(
            std::fs::read_to_string(cb.path().join("secrets/k")).unwrap(),
            "K\n"
        );
        assert_eq!(
            std::fs::read_to_string(cb.path().join(".gitignore")).unwrap(),
            "target/\n"
        );
    }

    let sha = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();
    assert!(!shadow_has_path(ws.path(), &id, &sha, ".env"));
    assert!(!shadow_has_path(ws.path(), &id, &sha, "secrets"));

    std::fs::write(cb.path().join("a.txt"), "changed\n").unwrap();
    GitCheckpointRepo
        .restore_to(ws.path(), &id, cb.path(), &cp0)
        .unwrap();
    assert!(cb.path().join(".env").exists(), "remembered ignored file");
    assert!(cb.path().join("secrets/k").exists());
}

#[test]
fn undo_keeps_a_file_snapshotted_before_it_was_ignored() {
    let (ws, cb, id) = fixture();
    std::fs::write(cb.path().join(".gitignore"), "target/\n").unwrap();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    let cp0 = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(0))
        .unwrap();
    std::fs::write(cb.path().join(".env"), "E\n").unwrap();
    let cp1 = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();
    assert!(shadow_has_path(ws.path(), &id, &cp1, ".env"));

    std::fs::write(cb.path().join(".gitignore"), "target/\n.env\n").unwrap();
    for _ in 0..2 {
        GitCheckpointRepo
            .restore_to(ws.path(), &id, cb.path(), &cp0)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(cb.path().join(".env")).unwrap(),
            "E\n",
            "an ignored file survives undo even when the snapshot holds it"
        );
    }
}

#[test]
fn undo_keeps_a_file_a_checkpoint_saw_ignored() {
    let (ws, cb, id) = fixture();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    let cp0 = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(0))
        .unwrap();
    std::fs::write(cb.path().join(".gitignore"), ".env\n").unwrap();
    std::fs::write(cb.path().join(".env"), "E\n").unwrap();
    let cp1 = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();
    assert!(!shadow_has_path(ws.path(), &id, &cp1, ".env"));

    std::fs::remove_file(cb.path().join(".gitignore")).unwrap();
    let cp2 = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(2))
        .unwrap();
    assert!(
        !shadow_has_path(ws.path(), &id, &cp2, ".env"),
        "a file a checkpoint saw ignored stays unsnapshotted after the rule is gone"
    );

    GitCheckpointRepo
        .restore_to(ws.path(), &id, cb.path(), &cp0)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(cb.path().join(".env")).unwrap(),
        "E\n",
        "undo must keep a file remembered as ignored"
    );
}

#[test]
fn undo_keeps_ignored_files_in_a_non_git_codebase() {
    let ws = TempDir::new().unwrap();
    let id = "snogit4".to_string();
    std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), &id)).unwrap();
    let cb = TempDir::new().unwrap(); // NOT a git repo
    std::fs::write(cb.path().join("a.txt"), "one\n").unwrap();
    std::fs::write(cb.path().join(".gitignore"), "target/\n").unwrap();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    let cp0 = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(0))
        .unwrap();
    std::fs::write(cb.path().join(".env"), "E\n").unwrap();
    GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();

    std::fs::write(cb.path().join(".gitignore"), "target/\n.env\n").unwrap();
    for _ in 0..2 {
        GitCheckpointRepo
            .restore_to(ws.path(), &id, cb.path(), &cp0)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(cb.path().join(".env")).unwrap(),
            "E\n",
            "undo must keep an ignored file in a non-git codebase"
        );
    }
}

#[test]
fn diff_reports_added_modified_deleted() {
    let (ws, cb, id) = fixture();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    let baseline = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(0))
        .unwrap();
    std::fs::write(cb.path().join("a.txt"), "two\n").unwrap();
    std::fs::write(cb.path().join("new.txt"), "x\n").unwrap();
    let final_sha = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();
    let ch = GitCheckpointRepo
        .diff_between(ws.path(), &id, &baseline, &final_sha)
        .unwrap()
        .unwrap();
    assert_eq!(ch.modified[0].path, "a.txt");
    assert_eq!(ch.added[0].path, "new.txt");
    assert!(ch.removed.is_empty());
    assert_eq!(ch.file_count, 2);
    assert_eq!(ch.added_lines, Some(2));
    assert_eq!(ch.removed_lines, Some(1));
}

#[test]
fn init_works_for_worktree_codebase() {
    use git2::WorktreeAddOptions;
    let ws = TempDir::new().unwrap();
    let id = "swt001".to_string();
    std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), &id)).unwrap();

    // main codebase repo with one commit
    let main = TempDir::new().unwrap();
    let repo = Repository::init(main.path()).unwrap();
    {
        let mut c = repo.config().unwrap();
        c.set_str("user.email", "t@t.com").unwrap();
        c.set_str("user.name", "T").unwrap();
    }
    std::fs::write(main.path().join("a.txt"), "one\n").unwrap();
    let mut idx = repo.index().unwrap();
    idx.add_path(Path::new("a.txt")).unwrap();
    idx.write().unwrap();
    let tree = repo.find_tree(idx.write_tree().unwrap()).unwrap();
    let sig = repo.signature().unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
        .unwrap();

    // linked worktree
    let wt_dir = TempDir::new().unwrap();
    let wt_path = wt_dir.path().join("wt");
    repo.worktree("wt", &wt_path, Some(&WorktreeAddOptions::new()))
        .unwrap();

    // init shadow db pointing at the WORKTREE
    GitCheckpointRepo.init(ws.path(), &id, &wt_path).unwrap();

    let git_dir = checkpoint_git_dir(ws.path(), &id);
    assert!(
        git_dir.join("HEAD").exists(),
        "shadow HEAD missing for worktree codebase"
    );
    let alt =
        std::fs::read_to_string(git_dir.join("objects").join("info").join("alternates")).unwrap();
    assert!(std::path::Path::new(alt.trim()).is_absolute());
    // alternates must point at the MAIN repo's objects (commondir), which actually exists
    assert!(
        std::path::Path::new(alt.trim()).exists(),
        "alternates objects dir must exist: {alt}"
    );
}

#[test]
fn records_calls_and_injects_error() {
    let mock = MockCheckpointRepo::new();
    let ws = PathBuf::from("/ws");
    let cb = PathBuf::from("/cb");

    mock.init(&ws, "s1", &cb).unwrap();
    let sha = mock
        .checkpoint(&ws, "s1", &cb, checkpoint_boundary(1))
        .unwrap();
    assert_eq!(sha, "mock-sha-1");
    assert_eq!(mock.init_calls(), vec!["s1".to_string()]);
    assert_eq!(
        mock.checkpoint_calls(),
        vec![("s1".to_string(), checkpoint_boundary(1))]
    );

    mock.inject_checkpoint_error("boom");
    let err = mock
        .checkpoint(&ws, "s1", &cb, checkpoint_boundary(2))
        .unwrap_err();
    assert!(err.to_string().contains("boom"));
    assert_eq!(mock.checkpoint_calls().len(), 2);

    mock.remove(&ws, "s1").unwrap();
    assert_eq!(mock.remove_calls(), vec!["s1".to_string()]);
}

#[test]
#[cfg(target_os = "linux")]
fn undo_keeps_an_ignored_file_with_a_non_utf8_name() {
    let (ws, cb, id) = fixture();
    let name = OsStr::from_bytes(b"\xff.env");
    std::fs::write(cb.path().join(".gitignore"), b"*\xff.env\n").unwrap();
    std::fs::write(cb.path().join(name), "E\n").unwrap();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    let cp0 = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(0))
        .unwrap();

    // The rule is gone, but the file was seen ignored: it must stay kept.
    std::fs::remove_file(cb.path().join(".gitignore")).unwrap();
    GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();
    std::fs::write(cb.path().join(name), "changed\n").unwrap();

    GitCheckpointRepo
        .restore_to(ws.path(), &id, cb.path(), &cp0)
        .unwrap();
    assert_eq!(
        std::fs::read(cb.path().join(name)).unwrap(),
        b"changed\n",
        "an ignored file with a non-utf8 name must keep its changed content"
    );
}

#[test]
fn tracked_path_behind_a_symlinked_folder_is_not_snapshotted() {
    let (ws, cb, id) = fixture();
    std::fs::create_dir_all(cb.path().join("data")).unwrap();
    std::fs::write(cb.path().join("data/f"), "inside\n").unwrap();
    let repo = Repository::open(cb.path()).unwrap();
    let parent = repo.head().unwrap().peel_to_commit().unwrap();
    let mut idx = repo.index().unwrap();
    idx.add_path(Path::new("data/f")).unwrap();
    idx.write().unwrap();
    let tree = repo.find_tree(idx.write_tree().unwrap()).unwrap();
    let sig = repo.signature().unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "track data/f", &tree, &[&parent])
        .unwrap();

    let outside = TempDir::new().unwrap();
    std::fs::write(outside.path().join("f"), "outside\n").unwrap();
    std::fs::remove_dir_all(cb.path().join("data")).unwrap();
    std::os::unix::fs::symlink(outside.path(), cb.path().join("data")).unwrap();

    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    let sha = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();
    GitCheckpointRepo
        .restore_to(ws.path(), &id, cb.path(), &sha)
        .unwrap();

    let meta = std::fs::symlink_metadata(cb.path().join("data")).unwrap();
    assert!(
        meta.file_type().is_symlink(),
        "undo must not replace the data symlink with a folder"
    );
    assert_eq!(
        std::fs::read_to_string(outside.path().join("f")).unwrap(),
        "outside\n",
        "the file outside the codebase must be untouched"
    );
}

#[test]
fn checkpoint_skips_a_write_temp_file() {
    let (ws, cb, id) = fixture();
    std::fs::create_dir_all(cb.path().join("sub")).unwrap();
    std::fs::write(cb.path().join(".gait-write-abc"), "tmp\n").unwrap();
    std::fs::write(cb.path().join("sub/.gait-write-def"), "tmp\n").unwrap();
    GitCheckpointRepo.init(ws.path(), &id, cb.path()).unwrap();
    let sha = GitCheckpointRepo
        .checkpoint(ws.path(), &id, cb.path(), checkpoint_boundary(1))
        .unwrap();
    assert!(
        !shadow_has_path(ws.path(), &id, &sha, ".gait-write-abc"),
        "a write temp file must not be checkpointed"
    );
    assert!(
        !shadow_has_path(ws.path(), &id, &sha, "sub/.gait-write-def"),
        "a nested write temp file must not be checkpointed"
    );
}

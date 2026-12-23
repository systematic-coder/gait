//! The directory of one supervised process, the lock that makes one writer of
//! its records, and the reconcile that finishes what a lost supervisor left.

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::completion::{
        notify_parent_unsigned, process_completion, NotifyOutcome,
    };
    use crate::session::process_machine::{Closed, Ended, Running, State};
    use std::os::unix::process::CommandExt as _;
    use tempfile::TempDir;

    const PARENT: &str = "sparent";

    fn gait_dir_with_parent() -> TempDir {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(crate::session::live::worktree_dir(dir.path(), PARENT)).unwrap();
        dir
    }

    fn record(gait_dir: &Path, name: &str, pid: i32, supervised: bool) -> pb::ProcessStart {
        let log_path = if supervised {
            supervise_dir(gait_dir, PARENT, name).join(LOG_FILE)
        } else {
            gait_dir.join("processes").join(PARENT).join(format!("{name}.log"))
        };
        if supervised {
            std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        }
        pb::ProcessStart {
            name: name.to_owned(),
            pid,
            pgid: pid,
            started_at: crate::process::proc_start_time(pid).unwrap_or(1),
            log_path: log_path.to_string_lossy().into_owned(),
            session: PARENT.to_owned(),
            ..Default::default()
        }
    }

    /// A pid above the kernel's maximum: never alive.
    const GONE: i32 = i32::MAX - 1;

    fn notices(gait_dir: &Path) -> usize {
        std::fs::read_to_string(crate::session::live::log_path(gait_dir, PARENT))
            .map(|log| log.lines().filter(|l| l.contains("processUpdate")).count())
            .unwrap_or(0)
    }

    fn only_run(gait_dir: &Path) -> (State, Option<i32>) {
        let runs = state_of(gait_dir).unwrap();
        assert_eq!(runs.len(), 1);
        (runs[0].1.clone(), runs[0].2)
    }

    /// A child in its own group that a thread reaps, as init would.
    fn sleeper() -> (i32, std::thread::JoinHandle<()>) {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let reaper = std::thread::spawn(move || {
            let _ = child.wait();
        });
        (pid, reaper)
    }

    #[test]
    fn names_that_could_leave_the_directory_are_refused() {
        let long = "a".repeat(65);
        for name in ["", "../x", ".x", "a/b", "a b", "a@1", long.as_str()] {
            assert!(validate_process_name(name).is_err(), "{name:?}");
        }
        let longest = "a".repeat(64);
        for name in ["x", "a.b_c-1", longest.as_str()] {
            assert!(validate_process_name(name).is_ok(), "{name:?}");
        }
    }

    #[test]
    fn the_directory_is_under_supervise_by_session_and_request() {
        assert_eq!(
            supervise_dir(Path::new("/g d:x"), "s1", "r1"),
            Path::new("/g d:x/supervise/s1/r1")
        );
    }

    #[test]
    fn a_held_lock_is_skipped() {
        let dir = gait_dir_with_parent();
        let rec = record(dir.path(), "svc", GONE, true);
        append_start(dir.path(), &rec).unwrap();
        let run_dir = Path::new(&rec.log_path).parent().unwrap();

        let held = try_lock(run_dir).unwrap().expect("a free lock");
        assert!(try_lock(run_dir).unwrap().is_none());
        assert!(reconcile(dir.path(), None).is_empty());
        assert_eq!(only_run(dir.path()), (State::Running(Running), None));
        assert_eq!(notices(dir.path()), 0);

        drop(held);
        assert_eq!(reconcile(dir.path(), None).len(), 1);
        assert_eq!(only_run(dir.path()), (State::Closed(Closed), Some(-9)));
        assert_eq!(notices(dir.path()), 1);
    }

    #[test]
    fn two_reconciles_at_once_send_one_notice() {
        for supervised in [true, false] {
            let dir = gait_dir_with_parent();
            append_start(dir.path(), &record(dir.path(), "svc", GONE, supervised)).unwrap();
            let barrier = std::sync::Barrier::new(2);
            let wakes: usize = std::thread::scope(|scope| {
                let both: Vec<_> = (0..2)
                    .map(|_| {
                        scope.spawn(|| {
                            barrier.wait();
                            reconcile(dir.path(), None).len()
                        })
                    })
                    .collect();
                both.into_iter().map(|t| t.join().unwrap()).sum()
            });
            reconcile(dir.path(), None);
            assert_eq!(wakes, 1, "supervised: {supervised}");
            assert_eq!(notices(dir.path()), 1, "supervised: {supervised}");
            assert_eq!(only_run(dir.path()).0, State::Closed(Closed));
            let raw = std::fs::read_to_string(dir.path().join("processes.jsonl")).unwrap();
            assert_eq!(raw.matches(r#""kind":"stop""#).count(), 1, "{raw}");
        }
    }

    #[test]
    fn notice_already_in_the_log_is_only_marked() {
        let dir = gait_dir_with_parent();
        let rec = record(dir.path(), "svc", GONE, true);
        append_start(dir.path(), &rec).unwrap();
        append_stop(dir.path(), "svc", 0).unwrap();
        let repos = crate::git::Repos::production();
        let sent =
            notify_parent_unsigned(dir.path(), &repos, PARENT, &process_completion(&rec, 0));
        assert!(matches!(sent, NotifyOutcome::Woke(_)), "{sent:?}");

        assert!(reconcile(dir.path(), None).is_empty());
        assert_eq!(notices(dir.path()), 1);
        assert_eq!(only_run(dir.path()), (State::Closed(Closed), Some(0)));
    }

    #[test]
    fn a_failed_append_writes_no_notified_line() {
        use std::os::unix::fs::PermissionsExt as _;
        for (supervised, exit) in [(true, -9), (false, EXIT_UNKNOWN)] {
            let dir = gait_dir_with_parent();
            append_start(dir.path(), &record(dir.path(), "svc", GONE, supervised)).unwrap();
            let log = crate::session::live::log_path(dir.path(), PARENT);
            std::fs::create_dir_all(log.parent().unwrap()).unwrap();
            std::fs::write(&log, "").unwrap();
            std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o400)).unwrap();

            assert!(reconcile(dir.path(), None).is_empty());
            assert_eq!(only_run(dir.path()), (State::Ended(Ended), Some(exit)));
            let raw = std::fs::read_to_string(dir.path().join("processes.jsonl")).unwrap();
            assert!(!raw.contains("notified"), "{raw}");

            std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(reconcile(dir.path(), None).len(), 1);
            assert_eq!(only_run(dir.path()), (State::Closed(Closed), Some(exit)));
            assert_eq!(notices(dir.path()), 1);
        }
    }

    #[test]
    fn a_legacy_record_alive_is_left_and_dead_is_noticed_once() {
        let dir = gait_dir_with_parent();
        let old = record(dir.path(), "old", GONE, false);
        append_start(dir.path(), &old).unwrap();
        append_stop(dir.path(), "old", 0).unwrap();
        let (pid, reaper) = sleeper();
        append_start(dir.path(), &record(dir.path(), "live", pid, false)).unwrap();

        assert!(reconcile(dir.path(), None).is_empty());
        assert_eq!(notices(dir.path()), 0);
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "a live legacy command is not killed");

        unsafe { libc::killpg(pid, libc::SIGKILL) };
        reaper.join().unwrap();
        assert_eq!(reconcile(dir.path(), None).len(), 1);
        assert!(reconcile(dir.path(), None).is_empty());
        assert_eq!(notices(dir.path()), 1);
        let runs = state_of(dir.path()).unwrap();
        assert_eq!((runs[0].1.clone(), runs[0].2), (State::Ended(Ended), Some(0)));
        assert_eq!(
            (runs[1].1.clone(), runs[1].2),
            (State::Closed(Closed), Some(EXIT_UNKNOWN))
        );
    }

    #[test]
    fn a_lost_supervisors_running_command_is_killed_and_noticed() {
        let dir = gait_dir_with_parent();
        let (pid, reaper) = sleeper();
        append_start(dir.path(), &record(dir.path(), "svc", pid, true)).unwrap();

        assert_eq!(reconcile(dir.path(), None).len(), 1);
        reaper.join().unwrap();
        assert_eq!(only_run(dir.path()), (State::Closed(Closed), Some(-9)));
        assert_eq!(notices(dir.path()), 1);
    }

    #[test]
    fn a_missing_parent_closes_without_a_wake() {
        let dir = TempDir::new().unwrap();
        append_start(dir.path(), &record(dir.path(), "svc", GONE, true)).unwrap();

        assert!(reconcile(dir.path(), None).is_empty());
        assert_eq!(only_run(dir.path()).0, State::Closed(Closed));
        let raw = std::fs::read_to_string(dir.path().join("processes.jsonl")).unwrap();
        assert!(raw.contains(r#""outcome":"no_parent""#), "{raw}");
    }
}

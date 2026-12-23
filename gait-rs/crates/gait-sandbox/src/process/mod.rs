//! Cascade group: the OS process group holding the current BLOCKING work
//! (brain, hands, blocking subagents + descendants). The TOP process owns it and
//! is never a member, so it can kill the group and survive to clean up. macOS
//! first; other targets get Noop. NOT gait's Docker `--container`.

use std::io;
use std::path::Path;
pub mod scope;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

/// The containment group allocated for one blocking subagent.
///
/// `handle` is passed to the child as `--cascade-group`. On Linux, `dir` is
/// retained so the parent can clean up the subagent's private groups after it
/// has reaped the child.
pub struct SubagentGroup {
    handle: Option<String>,
    #[cfg(target_os = "linux")]
    dir: Option<std::path::PathBuf>,
}

impl SubagentGroup {
    /// Return the handle which should be given to the blocking child.
    pub fn handle(&self) -> Option<&str> {
        self.handle.as_deref()
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
const STOP_GRACE: std::time::Duration = std::time::Duration::from_millis(300);

pub trait Containment: Send + Sync {
    /// Spawn a child INSIDE the cascade group; returns the Child so the owner
    /// can waitpid it (no zombies — S4).
    fn spawn_enrolled(&self, cmd: Command) -> io::Result<Child>;
    /// Configure `cmd` to join the cascade group and record the resulting pid
    /// (called by `enroll_tokio` after the tokio spawn). Distinct from
    /// `spawn_enrolled` because the brain uses `tokio::process::Command` so it
    /// can drive async I/O; hands use `std::process::Command` (sync wait).
    ///
    /// On the FIRST call the brain becomes the group leader (setsid pre_exec).
    /// On subsequent calls the hand joins via `process_group(pgid)`.
    ///
    /// Returns the pid to register after spawn.
    fn configure_enrolled(&self, cmd: &mut Command) -> io::Result<()>;
    /// Register a pid that was spawned after `configure_enrolled`. Must be
    /// called exactly once per `configure_enrolled` call so kill_all can reap.
    fn register_pid(&self, pid: i32);
    /// Spawn a process OUTSIDE the group (setsid breakaway); returns child + pgid.
    fn spawn_detached(&self, cmd: Command) -> io::Result<(Child, i32)>;
    /// Reap the whole group; idempotent; waitpids owned children.
    fn kill_all(&self) -> io::Result<()>;
    /// A requested stop (a signal or a cancel): record that it was requested,
    /// send SIGTERM to every enrolled process, and SIGKILL whatever is still
    /// alive `STOP_GRACE` later. Blocks for that long, so a caller that exits
    /// right after cannot lose the SIGKILL. Detached processes are not touched.
    /// Does not reap: `kill_all` at teardown does that, so the owner can still
    /// read how a child ended.
    fn stop(&self) -> io::Result<()>;
    /// Whether `stop` was called on this group.
    fn stop_requested(&self) -> bool;
    /// The handle naming this containment, or `None` if it is not yet realized.
    fn handle(&self) -> Option<String>;
    /// Allocate the private group used by one blocking subagent.
    fn subagent_group(&self) -> io::Result<SubagentGroup> {
        Ok(SubagentGroup {
            handle: self.handle(),
            #[cfg(target_os = "linux")]
            dir: None,
        })
    }
}

#[cfg(target_os = "linux")]
impl Drop for SubagentGroup {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            linux::cleanup_subagent_group(&dir);
        }
    }
}

/// Joins this process to the cascade group a parent named with `--cascade-group`
/// (`handle` is a cgroup v2 directory or a pgid). Every gait child the parent
/// enrolls on Linux receives the flag and calls this before it spawns anything,
/// so all its descendants land in the group. A no-op where the group is not a
/// kernel cgroup/pgid (other targets never pass the flag). A process that
/// misses the group is still reaped by its parent, so callers may ignore `Err`.
pub fn join_cascade_group(handle: &str) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        if handle.starts_with("/sys/fs/cgroup") {
            return std::fs::write(
                format!("{handle}/cgroup.procs"),
                std::process::id().to_string(),
            );
        }
        if let Ok(pgid) = handle.parse::<i32>() {
            // SAFETY: setpgid takes plain integers and touches only this process.
            if unsafe { libc::setpgid(0, pgid) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = handle;
    Ok(())
}

/// Configure a child to start with SIGINT ignored so that a Ctrl-C delivered
/// before it installs its own handler cannot kill it; use this only for a child
/// that installs a SIGINT handler (which also restores the default for that
/// child's own children).
pub fn ignore_interrupt_until_handled(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `signal` is async-signal-safe and this hook runs in the
        // child between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::signal(libc::SIGINT, libc::SIG_IGN) == libc::SIG_ERR {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }
    #[cfg(not(unix))]
    let _ = cmd;
}

// ── proc_start_time (relocated from session/processes.rs, D6) ────────────────────

/// Return the kernel-reported process start time (seconds since boot epoch on
/// macOS, clock ticks since boot on Linux) for the given pid. Returns `None`
/// on any error. The Linux path returns raw ticks; callers must compare with
/// a value obtained the same way, so units cancel out.
pub fn proc_start_time(pid: i32) -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        proc_start_time_macos(pid)
    }
    #[cfg(target_os = "linux")]
    {
        proc_start_time_linux(pid)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

#[cfg(target_os = "macos")]
fn proc_start_time_macos(pid: i32) -> Option<u64> {
    // On macOS (64-bit), p_un.__p_starttime is the FIRST field in extern_proc
    // (it is inside a union p_un at offset 0).
    // timeval on Darwin 64-bit: { tv_sec: i64, tv_usec: i32 } = 12 bytes, padded to 16.
    // We read KERN_PROC / KERN_PROC_PID into a raw buffer large enough for
    // kinfo_proc (~648 bytes on arm64/x86_64) and extract bytes [0..8] as tv_sec.
    const KINFO_PROC_SIZE: usize = 648;
    let mut buf = [0u8; KINFO_PROC_SIZE];
    let mut size: libc::size_t = KINFO_PROC_SIZE;
    let mut mib: [libc::c_int; 4] = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    let ret = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            4,
            buf.as_mut_ptr() as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if ret != 0 || size < 8 {
        return None;
    }
    // extern_proc.p_un.__p_starttime.tv_sec is at offset 0 of extern_proc,
    // and extern_proc is the first field of kinfo_proc (kp_proc).
    // On 64-bit Darwin tv_sec is a long (8 bytes, little-endian).
    let tv_sec = i64::from_ne_bytes(buf[0..8].try_into().ok()?);
    if tv_sec <= 0 {
        None
    } else {
        Some(tv_sec as u64)
    }
}

#[cfg(target_os = "linux")]
fn proc_start_time_linux(pid: i32) -> Option<u64> {
    use std::fs;
    // /proc/<pid>/stat — field 22 (1-indexed) is starttime (clock ticks since boot).
    let content = fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    // The second field is the comm wrapped in parens and may contain spaces.
    // Find the last ')' to skip the comm field safely.
    let after_comm = content.rfind(')')?.checked_add(1)?;
    let rest = content[after_comm..].trim_start();
    // Remaining fields are space-separated; starttime is at 0-indexed position 19
    // (fields 3..21 counting from after comm, 1-indexed fields 3–22 in the man page).
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let starttime_str = fields.get(19)?;
    starttime_str.parse::<u64>().ok()
}

/// Spawn `cmd` as a process fully outside the cascade group:
/// - its own session (setsid in pre_exec) so SIGHUP from the hand's exit is not delivered,
/// - stdout+stderr redirected to `log_path` (created/truncated),
/// - stdin closed (null).
///
/// Returns `(child, pgid, started_at)` where `pgid == pid` (setsid leader).
/// Drop `child` immediately if you do not intend to wait on it.
pub fn spawn_detached_to_file(mut cmd: Command, log_path: &Path) -> io::Result<(Child, i32, u64)> {
    let f = std::fs::File::create(log_path)?;
    let f2 = f.try_clone()?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(f))
        .stderr(Stdio::from(f2));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    let mut child = cmd.spawn()?;
    let pid = child.id() as i32;
    // After setsid the child is its own session+group leader, so pgid == pid.
    // Do NOT call getpgid here — it races the child's pre_exec.
    let started_at = match proc_start_time(pid) {
        Some(t) if t > 0 => t,
        _ => {
            // Cannot establish process identity — kill the child and fail the spawn.
            // This prevents recording an un-stoppable zombie process entry.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
            let _ = child.wait(); // reap
            return Err(std::io::Error::other(
                "spawn_detached_to_file: could not read process start time for identity tracking",
            ));
        }
    };
    Ok((child, pid, started_at))
}

pub fn establish(inherited: Option<String>) -> Arc<dyn Containment> {
    cfg_if_establish(inherited)
}

#[cfg(target_os = "linux")]
fn cfg_if_establish(inherited: Option<String>) -> Arc<dyn Containment> {
    linux::establish_linux(inherited)
}

#[cfg(target_os = "macos")]
fn cfg_if_establish(inherited: Option<String>) -> Arc<dyn Containment> {
    Arc::new(macos::CascadeGroup::new(inherited))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn cfg_if_establish(inherited: Option<String>) -> Arc<dyn Containment> {
    let _ = inherited;
    Arc::new(NoopContainment::new())
}

pub struct NoopContainment {
    stop_requested: std::sync::atomic::AtomicBool,
}
impl NoopContainment {
    pub fn new() -> Self {
        Self {
            stop_requested: std::sync::atomic::AtomicBool::new(false),
        }
    }
}
impl Default for NoopContainment {
    fn default() -> Self {
        Self::new()
    }
}
impl Containment for NoopContainment {
    fn spawn_enrolled(&self, mut cmd: Command) -> io::Result<Child> {
        cmd.spawn()
    }
    fn configure_enrolled(&self, _cmd: &mut Command) -> io::Result<()> {
        Ok(())
    }
    fn register_pid(&self, _pid: i32) {}
    fn spawn_detached(&self, mut cmd: Command) -> io::Result<(Child, i32)> {
        let c = cmd.spawn()?;
        let pid = c.id() as i32;
        Ok((c, pid))
    }
    fn kill_all(&self) -> io::Result<()> {
        Ok(())
    }
    fn stop(&self) -> io::Result<()> {
        self.stop_requested
            .store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    fn stop_requested(&self) -> bool {
        self.stop_requested
            .load(std::sync::atomic::Ordering::SeqCst)
    }
    fn handle(&self) -> Option<String> {
        None
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::sync::Mutex;

    use std::sync::atomic::AtomicBool;

    pub struct CascadeGroup {
        /// pgid naming the group. 0 until the first enrolled child (the brain)
        /// becomes leader, OR the inherited pgid (a subagent joining the parent's).
        pgid: AtomicI32,
        owned: Mutex<Vec<i32>>, // pids we waitpid in kill_all (S4) — store pids, not Child (no transmute)
        inherited: bool,
        killed: AtomicBool, // arm the SIGKILL timer once (review S2)
        stop_requested: AtomicBool,
    }
    impl CascadeGroup {
        pub fn new(inherited: Option<String>) -> Self {
            let pgid = inherited
                .as_deref()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            Self {
                pgid: AtomicI32::new(pgid),
                owned: Mutex::new(Vec::new()),
                inherited: inherited.is_some(),
                killed: AtomicBool::new(false),
                stop_requested: AtomicBool::new(false),
            }
        }
    }
    impl Containment for CascadeGroup {
        fn spawn_enrolled(&self, mut cmd: Command) -> io::Result<Child> {
            let pgid = self.pgid.load(Ordering::SeqCst);
            if pgid == 0 {
                // First child = the brain = new process group leader (setpgid(0,0)).
                // Stays in the spine's session so hands spawned by the spine can join.
                unsafe {
                    cmd.pre_exec(|| {
                        libc::setpgid(0, 0);
                        Ok(())
                    });
                }
                let child = cmd.spawn()?;
                self.pgid.store(child.id() as i32, Ordering::SeqCst);
                self.owned.lock().unwrap().push(child.id() as i32);
                Ok(child)
            } else {
                // Member (hand): join the leader's group. Sound because the brain is
                // spawned FIRST and is alive for the whole blocking turn (assert below).
                cmd.process_group(pgid);
                let child = cmd.spawn()?;
                self.owned.lock().unwrap().push(child.id() as i32);
                Ok(child)
            }
        }
        fn configure_enrolled(&self, cmd: &mut Command) -> io::Result<()> {
            let pgid = self.pgid.load(Ordering::SeqCst);
            if pgid == 0 {
                // First child (brain): new group leader via setpgid(0,0) — stays in
                // spine's session so hands from the spine can join the group.
                unsafe {
                    cmd.pre_exec(|| {
                        libc::setpgid(0, 0);
                        Ok(())
                    });
                }
            } else {
                // Subsequent children (hands): join the brain's group.
                debug_assert!(
                    self.pgid.load(Ordering::SeqCst) != 0,
                    "hand enrolled before brain: pgid must be set (brain must be spawned first)"
                );
                cmd.process_group(pgid);
            }
            Ok(())
        }
        fn register_pid(&self, pid: i32) {
            if pid <= 0 {
                return;
            }
            // If this is the first enrollment, the brain's pid IS the pgid.
            let prev = self
                .pgid
                .compare_exchange(0, pid, Ordering::SeqCst, Ordering::SeqCst);
            if prev.is_err() {
                // pgid already set (either inherited or brain already registered);
                // just track the pid for reaping.
            }
            self.owned.lock().unwrap().push(pid);
        }
        fn spawn_detached(&self, mut cmd: Command) -> io::Result<(Child, i32)> {
            unsafe {
                cmd.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
            let c = cmd.spawn()?;
            let pid = c.id() as i32;
            Ok((c, pid)) // setsid leader: pgid == pid
        }
        fn kill_all(&self) -> io::Result<()> {
            let pgid = self.pgid.load(Ordering::SeqCst);
            // Only the OWNER kills; never killpg(0) (our own group); arm SIGKILL once.
            if pgid > 0 && !self.inherited && !self.killed.swap(true, Ordering::SeqCst) {
                unsafe {
                    libc::killpg(pgid, libc::SIGTERM);
                }
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    // Guard pid-reuse: only SIGKILL if the group still exists (review S2).
                    if unsafe { libc::killpg(pgid, 0) } == 0 {
                        unsafe {
                            libc::killpg(pgid, libc::SIGKILL);
                        }
                    }
                });
            }
            // Reap owned children to avoid zombies (S4) — release mutex before blocking waitpid.
            let pids: Vec<i32> = self.owned.lock().unwrap().drain(..).collect();
            for pid in pids {
                // Retry on EINTR: tokio's SIGCHLD handler (or any signal) can
                // interrupt this blocking waitpid on a still-running child, and
                // without the retry that child leaks as a zombie. This is the sole
                // brain reaper on the spine's EOF/Terminated teardown paths, so the
                // retry is load-bearing, not cosmetic.
                loop {
                    let r = unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
                    if r == -1
                        && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                    {
                        continue;
                    }
                    break;
                }
            }
            Ok(())
        }
        fn stop(&self) -> io::Result<()> {
            self.stop_requested.store(true, Ordering::SeqCst);
            let pgid = self.pgid.load(Ordering::SeqCst);
            if pgid > 0 && !self.inherited {
                if !self.killed.load(Ordering::SeqCst) {
                    unsafe {
                        libc::killpg(pgid, libc::SIGTERM);
                    }
                    std::thread::sleep(STOP_GRACE);
                    if unsafe { libc::killpg(pgid, 0) } == 0 {
                        unsafe {
                            libc::killpg(pgid, libc::SIGKILL);
                        }
                    }
                } else {
                    std::thread::sleep(STOP_GRACE);
                }
            }
            Ok(())
        }
        fn stop_requested(&self) -> bool {
            self.stop_requested.load(Ordering::SeqCst)
        }
        fn handle(&self) -> Option<String> {
            let p = self.pgid.load(Ordering::SeqCst);
            if p > 0 {
                Some(p.to_string())
            } else {
                None
            }
        }
    }
}

// ── Linux cgroup v2 containment ───────────────────────────────────────────────
#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

    /// Per-process counter making cgroup directory names unique per owner
    /// containment. Without this, two concurrent turns in one process (e.g.
    /// gait-acp hosting many sessions) would share one `gait-{pid}` cgroup and
    /// `kill_all` on one turn would kill the others' brains.
    static NEXT_CGROUP_ID: AtomicU64 = AtomicU64::new(0);
    /// Serializes detached cgroup creation and cleanup within this process.
    static DETACHED_GROUPS: Mutex<()> = Mutex::new(());
    const SUBAGENT_PREFIX: &str = "subagent-";
    const SUBAGENT_WORK: &str = "work";
    const KILL_PASSES: usize = 100;

    // ── helpers ────────────────────────────────────────────────────────────────

    /// Try to create a delegated cgroup for this process.  Returns the path on
    /// success; returns `None` if cgroup v2 is not available/writable.
    fn try_create_cgroup(pid: u32, cgroup_id: u64) -> Option<std::path::PathBuf> {
        let uid = unsafe { libc::getuid() };
        let name = format!("gait-{pid}-{cgroup_id}");

        // Try the user-session delegated subtree first (systemd + user delegation).
        let candidates = [
            format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/{name}"),
            format!("/sys/fs/cgroup/{name}"),
        ];

        for candidate in &candidates {
            let p = std::path::PathBuf::from(candidate);
            if std::fs::create_dir_all(&p).is_ok() {
                // Verify cgroup.procs is writable.
                let procs = p.join("cgroup.procs");
                if procs.exists() {
                    // Kernel rule: a writer needs write access to the
                    // cgroup.procs file of the NEAREST COMMON ANCESTOR of the
                    // source cgroup (where the process lives now) and the
                    // destination cgroup. So before claiming this candidate,
                    // check that we could migrate ourselves into it.
                    let own = own_cgroup_path();
                    let dest = candidate
                        .strip_prefix("/sys/fs/cgroup")
                        .unwrap_or(candidate)
                        .to_string();
                    let writable = |ancestor: &str| -> bool {
                        let base = if ancestor == "/" {
                            "/sys/fs/cgroup/cgroup.procs".to_string()
                        } else {
                            format!("/sys/fs/cgroup{ancestor}/cgroup.procs")
                        };
                        let c = match std::ffi::CString::new(base) {
                            Ok(c) => c,
                            Err(_) => return false,
                        };
                        // SAFETY: access takes a NUL-terminated path and only
                        // queries permissions; it touches no memory we do not own.
                        unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
                    };
                    let migratable = match own.as_deref() {
                        Some(own) => migration_allowed(own, &dest, writable),
                        None => false,
                    };
                    if migratable {
                        return Some(p);
                    }
                    // Not migratable: undo the directory we just created and
                    // try the next candidate. Failure to rmdir is harmless.
                    if std::fs::remove_dir(&p).is_err() {
                        // Best-effort: failure (e.g. EBUSY) is harmless.
                    }
                }
            }
        }
        None
    }

    /// Return the cgroup v2 path of THIS process from /proc/self/cgroup —
    /// the path on the `0::<path>` line — or `None` if it cannot be read
    /// (e.g. no cgroup v2, or a non-Linux-shaped /proc).
    fn own_cgroup_path() -> Option<String> {
        let content = std::fs::read_to_string("/proc/self/cgroup").ok()?;
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("0::") {
                return Some(rest.to_string());
            }
        }
        None
    }

    /// Deepest directory that `own` and `dest` share, compared per path
    /// component. Both inputs are absolute cgroup v2 paths with a leading
    /// `/`; returns `/` when they share nothing but the root.
    fn common_cgroup_ancestor(own: &str, dest: &str) -> String {
        let mut ancestor = String::new();
        let mut own_parts = own.split('/').filter(|s| !s.is_empty()).peekable();
        let mut dest_parts = dest.split('/').filter(|s| !s.is_empty()).peekable();
        while let (Some(a), Some(b)) = (own_parts.peek(), dest_parts.peek()) {
            if a != b {
                break;
            }
            ancestor.push('/');
            ancestor.push_str(a);
            own_parts.next();
            dest_parts.next();
        }
        if ancestor.is_empty() {
            "/".to_string()
        } else {
            ancestor
        }
    }

    /// Whether migrating a process from `own` to `dest` is allowed. Delegates
    /// the decision to `writable`, called with the nearest common ancestor of
    /// the two cgroups — that is the file whose write permission the kernel
    /// requires for the move.
    fn migration_allowed(own: &str, dest: &str, writable: impl Fn(&str) -> bool) -> bool {
        let ancestor = common_cgroup_ancestor(own, dest);
        writable(&ancestor)
    }

    /// Try to rmdir `dir` up to `attempts` times, sleeping `pause` between
    /// failed attempts. A directory that is already gone (`NotFound`) counts
    /// as success. Returns true once the directory is removed.
    fn remove_cgroup_dir_with_retry(
        dir: &std::path::Path,
        attempts: u32,
        pause: std::time::Duration,
    ) -> bool {
        for _ in 0..attempts {
            match std::fs::remove_dir(dir) {
                Ok(()) => return true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
                Err(_) => {
                    std::thread::sleep(pause);
                }
            }
        }
        false
    }

    // ── CgroupContainment ──────────────────────────────────────────────────────

    pub struct CgroupContainment {
        /// The cgroup directory managed by this instance (None → degraded).
        cgroup_dir: Option<std::path::PathBuf>,
        /// pgid used when degraded to process-group model.
        pgid: AtomicI32,
        /// Pids to wait on in kill_all (no zombies).
        owned: Mutex<Vec<i32>>,
        /// True when this spine joined its parent's process group, which is not
        /// its to kill.
        inherited: bool,
        /// Arm SIGKILL once only.
        killed: AtomicBool,
        /// Set when a caller explicitly requests a stop.
        stop_requested: AtomicBool,
    }

    impl CgroupContainment {
        /// Create a fresh (non-inherited) cgroup containment for the top-level spine.
        pub fn new_owner() -> Self {
            let pid = std::process::id();
            let cgroup_id = NEXT_CGROUP_ID.fetch_add(1, Ordering::Relaxed);
            let cgroup_dir = try_create_cgroup(pid, cgroup_id);
            Self {
                cgroup_dir,
                pgid: AtomicI32::new(0),
                owned: Mutex::new(Vec::new()),
                inherited: false,
                killed: AtomicBool::new(false),
                stop_requested: AtomicBool::new(false),
            }
        }

        /// Inherit an existing handle from a parent spine.
        /// A cgroup handle names a blocking subagent's work directory.
        pub fn new_inherited(handle: String) -> Self {
            let handle_path = std::path::PathBuf::from(&handle);
            let cgroup_dir = if handle.starts_with("/sys/fs/cgroup") {
                Some(handle_path.join(SUBAGENT_WORK))
            } else {
                None
            };
            let pgid = if cgroup_dir.is_none() {
                handle.parse::<i32>().unwrap_or(0)
            } else {
                0
            };
            let inherited = cgroup_dir.is_none();
            Self {
                cgroup_dir,
                pgid: AtomicI32::new(pgid),
                owned: Mutex::new(Vec::new()),
                inherited,
                killed: AtomicBool::new(false),
                stop_requested: AtomicBool::new(false),
            }
        }

        fn in_cgroup_mode(&self) -> bool {
            self.cgroup_dir.is_some()
        }

        fn enroll_in_cgroup(&self, pid: u32) {
            if let Some(ref dir) = self.cgroup_dir {
                let _ = std::fs::write(dir.join("cgroup.procs"), pid.to_string());
            }
        }
    }

    pub(crate) fn cleanup_subagent_group(dir: &std::path::Path) {
        kill_cgroup(&dir.join(SUBAGENT_WORK));
        let dirs = cgroup_dirs(dir);
        for child in dirs.into_iter().rev() {
            if !remove_cgroup_dir_with_retry(&child, 20, Duration::from_millis(50)) {
                // Best effort: a process such as a wake may remain in N.
            }
        }
    }

    fn detached_base(dir: &std::path::Path) -> std::path::PathBuf {
        let mut base = dir.to_path_buf();
        loop {
            let is_work = base.file_name().and_then(|n| n.to_str()) == Some(SUBAGENT_WORK);
            let Some(parent) = base.parent() else { break };
            let parent_is_subagent = parent
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(SUBAGENT_PREFIX));
            if is_work && parent_is_subagent {
                let Some(grandparent) = parent.parent() else {
                    break;
                };
                base = grandparent.to_path_buf();
            } else {
                break;
            }
        }
        base
    }

    fn nested_work_parent_and_creator(path: &std::path::Path) -> Option<(std::path::PathBuf, i32)> {
        let subagent = if path.file_name().and_then(|n| n.to_str()) == Some(SUBAGENT_WORK) {
            path.parent()?
        } else if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.starts_with(SUBAGENT_PREFIX))
        {
            path
        } else {
            return None;
        };
        let name = subagent.file_name()?.to_str()?;
        let rest = name.strip_prefix(SUBAGENT_PREFIX)?;
        let pid = rest.split('-').next()?.parse().ok()?;
        Some((subagent.parent()?.to_path_buf(), pid))
    }

    /// Remove empty detached groups belonging to this containment or this process.
    fn remove_empty_detached_groups(dir: &std::path::Path) {
        let _lock = DETACHED_GROUPS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(parent) = dir.parent() else { return };
        let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
            return;
        };
        let prefix = format!("{name}-detached-");
        let process_prefix = format!("gait-{}-", std::process::id());
        let process_suffix = format!("-detached-{}", std::process::id());
        if let Ok(entries) = std::fs::read_dir(parent) {
            for entry in entries.flatten() {
                let entry_name = entry.file_name().to_string_lossy().into_owned();
                if entry_name.starts_with(&prefix)
                    || (entry_name.starts_with(&process_prefix)
                        && entry_name.ends_with(&process_suffix))
                {
                    let _ = std::fs::remove_dir(entry.path());
                }
            }
        }
    }

    unsafe fn add_cgroup_move_pre_exec(cmd: &mut Command, dir: &std::path::Path) {
        let path = std::ffi::CString::new(dir.join("cgroup.procs").to_string_lossy().as_bytes())
            .expect("cgroup path cannot contain NUL");
        cmd.pre_exec(move || {
            let fd = libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let data = b"0";
            let written = libc::write(fd, data.as_ptr().cast(), data.len());
            let close_result = libc::close(fd);
            if written != data.len() as isize {
                return Err(io::Error::last_os_error());
            }
            if close_result != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    fn cgroup_dirs(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut dirs = vec![dir.to_path_buf()];
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                if entry.path().is_dir() {
                    dirs.extend(cgroup_dirs(&entry.path()));
                }
            }
        }
        dirs
    }

    fn kill_cgroup(dir: &std::path::Path) {
        let kill_file = dir.join("cgroup.kill");
        if kill_file.exists() {
            let _ = std::fs::write(&kill_file, "1");
            return;
        }
        kill_members(dir);
    }

    fn kill_members(dir: &std::path::Path) {
        let self_pid = std::process::id() as i32;
        kill_until_gone(
            || {
                cgroup_dirs(dir)
                    .into_iter()
                    .flat_map(|group| {
                        std::fs::read_to_string(group.join("cgroup.procs"))
                            .into_iter()
                            .flat_map(|contents| {
                                contents
                                    .lines()
                                    .filter_map(|line| line.trim().parse::<i32>().ok())
                                    .collect::<Vec<_>>()
                            })
                    })
                    .collect()
            },
            |pid| unsafe {
                libc::kill(pid, libc::SIGKILL);
            },
            self_pid,
        );
    }

    /// Repeat because live members can create processes in already-read groups;
    /// keep ourselves for last so cleanup can finish without killing the caller early.
    fn kill_until_gone(
        mut members: impl FnMut() -> Vec<i32>,
        mut kill: impl FnMut(i32),
        self_pid: i32,
    ) {
        let mut last_contains_self = false;
        for pass in 0..KILL_PASSES {
            let pids = members();
            last_contains_self = pids.contains(&self_pid);
            let mut killed = false;
            for pid in kill_order(pids, self_pid) {
                if pid != self_pid {
                    kill(pid);
                    killed = true;
                }
            }
            if !killed {
                break;
            }
            if pass + 1 < KILL_PASSES {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        if last_contains_self {
            kill(self_pid);
        }
    }

    fn kill_order(pids: Vec<i32>, self_pid: i32) -> Vec<i32> {
        let mut order = Vec::with_capacity(pids.len());
        let mut contains_self = false;
        for pid in pids {
            if pid <= 0 {
                continue;
            }
            if pid == self_pid {
                contains_self = true;
            } else {
                order.push(pid);
            }
        }
        if contains_self {
            order.push(self_pid);
        }
        order
    }

    fn term_cgroup(dir: &std::path::Path, self_pid: i32) {
        for group in cgroup_dirs(dir) {
            if let Ok(contents) = std::fs::read_to_string(group.join("cgroup.procs")) {
                for line in contents.lines() {
                    if let Ok(pid) = line.trim().parse::<i32>() {
                        if pid > 0 && pid != self_pid {
                            unsafe {
                                libc::kill(pid, libc::SIGTERM);
                            }
                        }
                    }
                }
            }
        }
    }

    impl Drop for CgroupContainment {
        fn drop(&mut self) {
            if let Some(ref dir) = self.cgroup_dir {
                // Best-effort cleanup of this turn's cgroup dirs. rmdir fails
                // harmlessly while processes remain inside; ignore all errors.
                // A freshly killed cgroup is still draining: retry briefly.
                for child in cgroup_dirs(dir).into_iter().rev() {
                    if !remove_cgroup_dir_with_retry(&child, 20, Duration::from_millis(50)) {
                        // Best-effort: failure (e.g. EBUSY) is harmless.
                    }
                }
                remove_empty_detached_groups(dir);
            }
        }
    }

    impl Containment for CgroupContainment {
        fn subagent_group(&self) -> io::Result<SubagentGroup> {
            let Some(parent) = self.cgroup_dir.as_ref() else {
                return Ok(SubagentGroup {
                    handle: self.handle(),
                    dir: None,
                });
            };
            let id = NEXT_CGROUP_ID.fetch_add(1, Ordering::Relaxed);
            let dir = parent.join(format!("{SUBAGENT_PREFIX}{}-{id}", std::process::id()));
            std::fs::create_dir_all(dir.join(SUBAGENT_WORK))?;
            Ok(SubagentGroup {
                handle: Some(dir.to_string_lossy().into_owned()),
                dir: Some(dir),
            })
        }

        fn spawn_enrolled(&self, mut cmd: Command) -> io::Result<Child> {
            if self.in_cgroup_mode() {
                if let Some(ref dir) = self.cgroup_dir {
                    // Move the child before it can fork, without requiring a gait
                    // command-line parser.
                    unsafe { add_cgroup_move_pre_exec(&mut cmd, dir) };
                }
                let child = cmd.spawn()?;
                let pid = child.id();
                self.owned.lock().unwrap().push(pid as i32);
                Ok(child)
            } else {
                // Degrade: pgid mode
                let pgid = self.pgid.load(Ordering::SeqCst);
                if pgid == 0 {
                    unsafe {
                        cmd.pre_exec(|| {
                            libc::setpgid(0, 0);
                            Ok(())
                        });
                    }
                    let child = cmd.spawn()?;
                    self.pgid.store(child.id() as i32, Ordering::SeqCst);
                    self.owned.lock().unwrap().push(child.id() as i32);
                    Ok(child)
                } else {
                    cmd.process_group(pgid);
                    let child = cmd.spawn()?;
                    self.owned.lock().unwrap().push(child.id() as i32);
                    Ok(child)
                }
            }
        }

        fn configure_enrolled(&self, cmd: &mut Command) -> io::Result<()> {
            if self.in_cgroup_mode() {
                // Inject --cascade-group so the spawned child self-assigns race-free.
                if let Some(ref dir) = self.cgroup_dir {
                    cmd.arg("--cascade-group").arg(dir.as_os_str());
                }
                Ok(())
            } else {
                let pgid = self.pgid.load(Ordering::SeqCst);
                if pgid == 0 {
                    unsafe {
                        cmd.pre_exec(|| {
                            libc::setpgid(0, 0);
                            Ok(())
                        });
                    }
                } else {
                    cmd.process_group(pgid);
                }
                Ok(())
            }
        }

        fn register_pid(&self, pid: i32) {
            if pid <= 0 {
                return;
            }
            if self.in_cgroup_mode() {
                self.enroll_in_cgroup(pid as u32);
            } else {
                let prev = self
                    .pgid
                    .compare_exchange(0, pid, Ordering::SeqCst, Ordering::SeqCst);
                let _ = prev;
            }
            self.owned.lock().unwrap().push(pid);
        }

        fn spawn_detached(&self, mut cmd: Command) -> io::Result<(Child, i32)> {
            let _lock = self.in_cgroup_mode().then(|| {
                DETACHED_GROUPS
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            });
            if self.in_cgroup_mode() {
                let dir = self.cgroup_dir.as_ref().unwrap();
                let group = std::path::PathBuf::from(format!(
                    "{}-detached-{}",
                    detached_base(dir).display(),
                    std::process::id()
                ));
                std::fs::create_dir_all(&group)?;
                // SAFETY: the hook only writes the child pid to the cgroup's procs file.
                unsafe { add_cgroup_move_pre_exec(&mut cmd, &group) };
            }
            // SAFETY: setsid is async-signal-safe and runs between fork and exec.
            unsafe {
                cmd.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
            let child = cmd.spawn()?;
            let pid = child.id() as i32;
            Ok((child, pid))
        }

        fn kill_all(&self) -> io::Result<()> {
            if self.in_cgroup_mode() {
                // Kill the cgroup whether we own it or inherited it — if the parent
                // died (pidfd watch fired), we must reap our own children.
                // The `inherited` flag only controls cleanup (rmdir), not the kill.
                if !self.killed.swap(true, Ordering::SeqCst) {
                    if let Some(ref dir) = self.cgroup_dir {
                        kill_cgroup(dir);
                    }
                }
            } else {
                let pgid = self.pgid.load(Ordering::SeqCst);
                if pgid > 0 && !self.inherited && !self.killed.swap(true, Ordering::SeqCst) {
                    unsafe {
                        libc::killpg(pgid, libc::SIGTERM);
                    }
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(300));
                        if unsafe { libc::killpg(pgid, 0) } == 0 {
                            unsafe {
                                libc::killpg(pgid, libc::SIGKILL);
                            }
                        }
                    });
                }
            }
            // Reap owned children. WNOHANG: a return of 0 means "alive, not yet
            // reaped" (tokio's orphan reaper backstops on drop) and breaks; only
            // -1/EINTR is a signal-interrupted call worth retrying.
            let pids: Vec<i32> = self.owned.lock().unwrap().drain(..).collect();
            for pid in pids {
                loop {
                    let r = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
                    if r == -1
                        && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                    {
                        continue;
                    }
                    break;
                }
            }
            Ok(())
        }

        fn stop(&self) -> io::Result<()> {
            self.stop_requested.store(true, Ordering::SeqCst);
            if let Some(ref dir) = self.cgroup_dir {
                term_cgroup(dir, std::process::id() as i32);
                std::thread::sleep(STOP_GRACE);
                kill_cgroup(dir);
            } else {
                let pgid = self.pgid.load(Ordering::SeqCst);
                if pgid > 0 && !self.inherited {
                    if !self.killed.load(Ordering::SeqCst) {
                        unsafe {
                            libc::killpg(pgid, libc::SIGTERM);
                        }
                        std::thread::sleep(STOP_GRACE);
                        if unsafe { libc::killpg(pgid, 0) } == 0 {
                            unsafe {
                                libc::killpg(pgid, libc::SIGKILL);
                            }
                        }
                    } else {
                        std::thread::sleep(STOP_GRACE);
                    }
                }
            }
            Ok(())
        }

        fn stop_requested(&self) -> bool {
            self.stop_requested.load(Ordering::SeqCst)
        }

        fn handle(&self) -> Option<String> {
            if let Some(ref dir) = self.cgroup_dir {
                Some(dir.to_string_lossy().into_owned())
            } else {
                let p = self.pgid.load(Ordering::SeqCst);
                if p > 0 {
                    Some(p.to_string())
                } else {
                    None
                }
            }
        }
    }

    // ── pidfd parent-watch ─────────────────────────────────────────────────────

    /// Spawn a background task that watches a group's creator via pidfd.
    /// The returned bool is true when the process is already gone and no watch was installed.
    pub fn spawn_pidfd_watch(group: std::path::PathBuf, creator: i32) -> bool {
        use std::os::unix::io::{FromRawFd, OwnedFd};
        use tokio::io::unix::AsyncFd;

        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, creator, 0) };
        if fd < 0 {
            return std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        }
        let raw_fd = fd as std::os::unix::io::RawFd;
        // Mark non-blocking so AsyncFd can poll it.
        unsafe {
            let flags = libc::fcntl(raw_fd, libc::F_GETFL, 0);
            libc::fcntl(raw_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }

        tokio::spawn(async move {
            // Safety: we just created this fd and own it.
            let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
            let async_fd = match AsyncFd::new(owned) {
                Ok(a) => a,
                Err(_) => return,
            };
            // Wait for the pidfd to become readable — that means the parent exited.
            let _ = async_fd.readable().await;
            kill_cgroup(&group);
        });
        false
    }

    // ── factory ────────────────────────────────────────────────────────────────

    pub fn establish_linux(inherited: Option<String>) -> Arc<dyn Containment> {
        if let Some(handle) = inherited {
            let c = CgroupContainment::new_inherited(handle);
            if let Some((parent, creator)) = c
                .cgroup_dir
                .as_deref()
                .and_then(nested_work_parent_and_creator)
            {
                if spawn_pidfd_watch(parent.clone(), creator) {
                    kill_cgroup(&parent);
                }
            }
            Arc::new(c)
        } else {
            let c = CgroupContainment::new_owner();
            Arc::new(c)
        }
    }

    // ── tests ──────────────────────────────────────────────────────────────────

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::process::ExitStatusExt;
        use std::path::PathBuf;
        use std::time::{Duration, Instant};

        fn test_dir() -> PathBuf {
            let dir = std::env::temp_dir().join(format!(
                "gait-stop-test-{}-{}",
                std::process::id(),
                NEXT_CGROUP_ID.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&dir).expect("create test directory");
            dir
        }

        fn process_group_containment() -> CgroupContainment {
            CgroupContainment {
                cgroup_dir: None,
                pgid: AtomicI32::new(0),
                owned: Mutex::new(Vec::new()),
                inherited: false,
                killed: AtomicBool::new(false),
                stop_requested: AtomicBool::new(false),
            }
        }

        fn wait_ready(path: &std::path::Path) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if path.exists() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("child did not become ready: {}", path.display());
        }

        fn wait_dead(child: &mut Child, deadline: Duration) -> Option<std::process::ExitStatus> {
            let end = Instant::now() + deadline;
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => return Some(status),
                    Ok(None) => {}
                    Err(error) if error.raw_os_error() == Some(libc::ECHILD) => {
                        return Some(std::process::ExitStatus::from_raw(libc::SIGKILL));
                    }
                    Err(error) => panic!("try_wait: {error}"),
                }
                if Instant::now() >= end {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        #[test]
        fn the_kill_fallback_kills_its_own_process_last() {
            assert_eq!(kill_order(vec![11, 22, 33, 44], 33), vec![11, 22, 44, 33]);
            assert_eq!(kill_order(vec![11, 22, 44], 33), vec![11, 22, 44]);
            assert_eq!(kill_order(vec![11, 0, 22], 33), vec![11, 22]);
        }

        #[test]
        fn the_kill_fallback_repeats_until_only_itself_remains() {
            let mut reads = vec![vec![11, 33], vec![22, 33], vec![33]];
            let mut killed = Vec::new();
            kill_until_gone(|| reads.remove(0), |pid| killed.push(pid), 33);
            assert_eq!(killed, vec![11, 22, 33]);

            let mut reads = vec![vec![11], vec![]];
            let mut killed = Vec::new();
            kill_until_gone(|| reads.remove(0), |pid| killed.push(pid), 33);
            assert_eq!(killed, vec![11]);
        }

        #[test]
        fn the_kill_fallback_gives_up_and_still_kills_itself_last() {
            let mut killed = Vec::new();
            kill_until_gone(|| vec![11, 33], |pid| killed.push(pid), 33);
            assert_eq!(killed.len(), KILL_PASSES + 1);
            assert_eq!(killed.iter().filter(|&&pid| pid == 11).count(), KILL_PASSES);
            assert_eq!(killed.iter().filter(|&&pid| pid == 33).count(), 1);
            assert_eq!(killed.last(), Some(&33));
        }

        fn kill_and_wait(child: &mut Child) {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => {
                    let _ = child.kill();
                }
                Err(error) if error.raw_os_error() == Some(libc::ECHILD) => return,
                Err(error) => panic!("try_wait before cleanup: {error}"),
            }
            let _ = child.wait();
        }

        struct ChildCleanup(Option<Child>);

        struct DirCleanup(Vec<PathBuf>);

        impl Drop for DirCleanup {
            fn drop(&mut self) {
                for path in &self.0 {
                    remove_cgroup_dir_with_retry(path, 20, Duration::from_millis(50));
                }
            }
        }

        impl Drop for ChildCleanup {
            fn drop(&mut self) {
                if let Some(child) = &mut self.0 {
                    kill_and_wait(child);
                }
            }
        }

        fn enrolled_script(
            containment: &CgroupContainment,
            script: &str,
            ready: &std::path::Path,
            mark: Option<&std::path::Path>,
        ) -> Child {
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg(script).env("READY", ready);
            if let Some(mark) = mark {
                cmd.env("MARK", mark);
            }
            containment
                .configure_enrolled(&mut cmd)
                .expect("configure enrolled child");
            let child = cmd.spawn().expect("spawn enrolled child");
            containment.register_pid(child.id() as i32);
            child
        }

        fn owner_for_mode(cgroup: bool) -> Option<CgroupContainment> {
            if cgroup {
                let c = CgroupContainment::new_owner();
                if c.cgroup_dir.is_none() {
                    eprintln!("skipped: no cgroup v2 delegation");
                    return None;
                }
                eprintln!("containment mode: cgroup");
                Some(c)
            } else {
                eprintln!("containment mode: process-group");
                Some(process_group_containment())
            }
        }

        fn test_sigterm_first(cgroup: bool) {
            let Some(c) = owner_for_mode(cgroup) else {
                return;
            };
            let dir = test_dir();
            let ready = dir.join("ready");
            let mark = dir.join("mark");
            let script = "trap 'echo got > \"$MARK\"; exit 0' TERM; : > \"$READY\"; i=0; while [ $i -lt 1200 ]; do sleep 0.05; i=$((i+1)); done";
            let mut child = enrolled_script(&c, script, &ready, Some(&mark));
            wait_ready(&ready);
            assert!(!c.stop_requested());
            c.stop().expect("stop");
            assert!(c.stop_requested());
            let status = wait_dead(&mut child, Duration::from_secs(2));
            if status.is_none() {
                kill_and_wait(&mut child);
            }
            assert!(status.expect("child did not exit after stop").success());
            assert!(mark.exists(), "SIGTERM trap did not run");
            let _ = c.kill_all();
            let _ = std::fs::remove_dir_all(dir);
        }

        fn test_sigkill_ignoring_term(cgroup: bool) {
            let Some(c) = owner_for_mode(cgroup) else {
                return;
            };
            let dir = test_dir();
            let ready = dir.join("ready");
            let script = "trap '' TERM; : > \"$READY\"; i=0; while [ $i -lt 1200 ]; do sleep 0.05; i=$((i+1)); done";
            let mut child = enrolled_script(&c, script, &ready, None);
            wait_ready(&ready);
            let started = Instant::now();
            c.stop().expect("stop");
            let elapsed = started.elapsed();
            let status = wait_dead(&mut child, Duration::from_secs(2));
            if status.is_none() {
                kill_and_wait(&mut child);
            }
            let status = status.expect("child did not exit after stop");
            assert_eq!(status.signal(), Some(libc::SIGKILL));
            assert!(
                elapsed >= Duration::from_millis(250),
                "stop returned too soon: {elapsed:?}"
            );
            let _ = c.kill_all();
            let _ = std::fs::remove_dir_all(dir);
        }

        fn test_spares_detached_peer(cgroup: bool) {
            let Some(c) = owner_for_mode(cgroup) else {
                return;
            };
            let dir = test_dir();
            let ready = dir.join("ready");
            let enrolled_ready = dir.join("enrolled-ready");
            let script = "trap '' TERM; : > \"$READY\"; i=0; while [ $i -lt 1200 ]; do sleep 0.05; i=$((i+1)); done";
            let mut enrolled = enrolled_script(&c, script, &enrolled_ready, None);
            wait_ready(&enrolled_ready);

            let peer_script = ": > \"$READY\"; exec sleep 60";
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg(peer_script).env("READY", &ready);
            let (mut peer, _) = c.spawn_detached(cmd).expect("spawn detached peer");
            wait_ready(&ready);
            c.stop().expect("stop");
            std::thread::sleep(Duration::from_millis(500));
            assert!(peer.try_wait().expect("try_wait peer").is_none());
            kill_and_wait(&mut peer);
            kill_and_wait(&mut enrolled);
            let _ = c.kill_all();
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn stop_sends_sigterm_first_in_cgroup_mode() {
            test_sigterm_first(true);
        }

        #[test]
        fn stop_sends_sigterm_first_in_process_group_mode() {
            test_sigterm_first(false);
        }

        #[test]
        fn stop_sigkills_what_ignores_sigterm_in_cgroup_mode() {
            test_sigkill_ignoring_term(true);
        }

        #[test]
        fn stop_sigkills_what_ignores_sigterm_in_process_group_mode() {
            test_sigkill_ignoring_term(false);
        }

        #[test]
        fn stop_spares_a_detached_peer_in_cgroup_mode() {
            test_spares_detached_peer(true);
        }

        #[test]
        fn stop_spares_a_detached_peer_in_process_group_mode() {
            test_spares_detached_peer(false);
        }

        #[test]
        fn kill_all_after_stop_still_kills_at_once_in_cgroup_mode() {
            let Some(c) = owner_for_mode(true) else {
                return;
            };
            let dir = test_dir();
            let ready = dir.join("ready");
            let mut child = enrolled_script(
                &c,
                "trap '' TERM; : > \"$READY\"; i=0; while [ $i -lt 1200 ]; do sleep 0.05; i=$((i+1)); done",
                &ready,
                None,
            );
            wait_ready(&ready);
            let c = Arc::new(c);
            let stopper = Arc::clone(&c);
            let thread = std::thread::spawn(move || stopper.stop().expect("stop"));
            while !c.stop_requested() {
                std::thread::yield_now();
            }
            let kill_started = Instant::now();
            c.kill_all().expect("kill_all");
            let kill_elapsed = kill_started.elapsed();
            let deadline = Instant::now() + Duration::from_millis(200);
            let dead = loop {
                match child.try_wait() {
                    Ok(Some(_)) => break true,
                    Ok(None) => {}
                    Err(error) if error.raw_os_error() == Some(libc::ECHILD) => break true,
                    Err(error) => panic!("try_wait: {error}"),
                }
                if Instant::now() >= deadline {
                    break false;
                }
                std::thread::sleep(Duration::from_millis(10));
            };
            thread.join().expect("stop thread");
            assert!(dead, "child survived kill_all");
            assert!(kill_elapsed < Duration::from_millis(200));
            let _ = std::fs::remove_dir_all(dir);
            drop(c);
        }

        #[test]
        fn linux_enroll_then_kill() {
            let c = establish_linux(None);
            let mut cmd = std::process::Command::new("sleep");
            cmd.arg("60");
            let mut child = c.spawn_enrolled(cmd).expect("spawn sleep");
            let pid = child.id() as i32;

            c.kill_all().expect("kill_all");
            // Give it a moment to die.
            std::thread::sleep(std::time::Duration::from_millis(200));

            // Reap the child first to ensure it's not a zombie.
            let _ = child.wait();
            // After kill_all + reap, kill(pid, 0) must return ESRCH (-1) meaning dead.
            // Try kill(0) — ESRCH means dead.
            let alive = unsafe { libc::kill(pid, 0) };
            assert_eq!(
                alive, -1,
                "kill_all should have terminated child (pid {pid}), but kill(pid,0) returned {alive}"
            );
        }

        fn test_detached_survives(cgroup: bool) {
            let Some(c) = owner_for_mode(cgroup) else {
                return;
            };
            let handle = c.handle();
            let dir = test_dir();
            let args = dir.join("args");
            let ready = dir.join("ready");
            let enrolled_ready = dir.join("enrolled-ready");
            let detached_dir = if cgroup {
                handle.as_ref().map(|handle| {
                    std::path::PathBuf::from(format!("{handle}-detached-{}", std::process::id()))
                })
            } else {
                None
            };
            let _dirs = DirCleanup(detached_dir.clone().into_iter().collect());
            let enrolled_command = " : > \"$READY\"; exec sleep 60";
            let enrolled = enrolled_script(&c, enrolled_command, &enrolled_ready, None);
            let mut enrolled_cleanup = ChildCleanup(Some(enrolled));
            wait_ready(&enrolled_ready);
            let mut cmd = Command::new("sh");
            cmd.arg("-c")
                .arg("echo \"$#\" > \"$ARGS\"; : > \"$READY\"; exec sleep 60")
                .env("ARGS", &args)
                .env("READY", &ready);
            let (child, pid) = c.spawn_detached(cmd).expect("spawn detached");
            let mut cleanup = ChildCleanup(Some(child));
            assert_eq!(unsafe { libc::getsid(pid) }, pid);
            wait_ready(&ready);
            if cgroup {
                assert!(detached_dir.as_ref().expect("detached directory").exists());
            }
            assert_eq!(
                std::fs::read_to_string(&args)
                    .expect("detached child arguments")
                    .trim(),
                "0",
                "no argument appended"
            );
            assert!(cleanup
                .0
                .as_mut()
                .expect("detached child")
                .try_wait()
                .expect("try_wait detached child")
                .is_none());
            c.stop().expect("stop");
            c.kill_all().expect("kill_all");
            assert!(wait_dead(
                enrolled_cleanup.0.as_mut().expect("enrolled child"),
                Duration::from_secs(2)
            )
            .is_some());
            drop(c);
            std::thread::sleep(Duration::from_millis(500));
            assert!(cleanup
                .0
                .as_mut()
                .expect("detached child")
                .try_wait()
                .expect("try_wait detached child")
                .is_none());

            kill_and_wait(cleanup.0.as_mut().expect("detached child"));
            std::fs::remove_dir_all(dir).expect("remove test directory");
        }

        #[test]
        fn a_detached_child_survives_stop_kill_and_drop_in_cgroup_mode() {
            test_detached_survives(true);
        }

        #[test]
        fn a_detached_child_survives_stop_kill_and_drop_in_process_group_mode() {
            test_detached_survives(false);
        }

        #[test]
        fn a_detached_spawn_that_cannot_create_its_group_fails() {
            let tmp = test_dir();
            let mut c = process_group_containment();
            c.cgroup_dir = Some(tmp.join("gait-x"));
            let blocked = tmp.join(format!("gait-x-detached-{}", std::process::id()));
            std::fs::write(&blocked, b"not a cgroup").expect("write blocking file");
            let mark = tmp.join("mark");
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg(": > \"$MARK\"").env("MARK", &mark);
            assert!(c.spawn_detached(cmd).is_err());
            std::thread::sleep(Duration::from_millis(200));
            assert!(!mark.exists());
            drop(c);
            std::fs::remove_dir_all(tmp).expect("remove test directory");
        }

        #[test]
        fn a_detached_spawn_that_cannot_enter_its_group_fails() {
            let tmp = test_dir();
            let mut c = process_group_containment();
            c.cgroup_dir = Some(tmp.join("gait-x"));
            let mark = tmp.join("mark");
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg(": > \"$MARK\"").env("MARK", &mark);
            assert!(c.spawn_detached(cmd).is_err());
            std::thread::sleep(Duration::from_millis(200));
            assert!(!mark.exists());
            drop(c);
            std::fs::remove_dir_all(tmp).expect("remove test directory");
        }

        #[test]
        fn drop_removes_empty_detached_groups_and_waits_for_no_live_peer() {
            let Some(owner) = owner_for_mode(true) else {
                return;
            };
            let handle = owner.handle().expect("cgroup handle");
            let own_empty = std::path::PathBuf::from(format!("{handle}-detached-1"));
            let own_pid = std::process::id();
            let earlier_empty = Path::new(&handle)
                .with_file_name(format!("gait-{own_pid}-999999-detached-{own_pid}"));
            let other_empty =
                Path::new(&handle).with_file_name(format!("gait-1-0-detached-{own_pid}"));
            let peer_group = std::path::PathBuf::from(format!("{handle}-detached-{own_pid}"));
            let mut dirs = DirCleanup(Vec::new());
            std::fs::create_dir(&own_empty).expect("create owned empty group");
            dirs.0.push(own_empty.clone());
            std::fs::create_dir(&earlier_empty).expect("create earlier empty group");
            dirs.0.push(earlier_empty.clone());
            std::fs::create_dir(&other_empty).expect("create peer empty group");
            dirs.0.push(other_empty.clone());

            let mut cmd = Command::new("sleep");
            cmd.arg("60");
            let (peer, _) = owner.spawn_detached(cmd).expect("spawn detached peer");
            dirs.0.push(peer_group.clone());
            let mut cleanup = ChildCleanup(Some(peer));
            let started = Instant::now();
            drop(owner);
            let elapsed = started.elapsed();
            assert!(
                elapsed < Duration::from_millis(500),
                "drop took {elapsed:?}"
            );
            assert!(cleanup
                .0
                .as_mut()
                .expect("detached peer")
                .try_wait()
                .expect("try_wait detached peer")
                .is_none());
            assert!(peer_group.exists());
            assert!(!own_empty.exists());
            assert!(!earlier_empty.exists());
            assert!(other_empty.exists());

            kill_and_wait(cleanup.0.as_mut().expect("detached peer"));
        }

        /// Regression: two owner containments in ONE process (gait-acp hosts
        /// many sessions) must get distinct cgroup dirs, so kill_all on one
        /// turn cannot kill the other turns' brains.
        #[test]
        fn linux_two_owners_do_not_kill_each_other() {
            // Build the owners concretely so we can see whether cgroup v2 mode
            // is actually available (the trait hides cgroup_dir from us).
            let a = CgroupContainment::new_owner();
            if a.cgroup_dir.is_none() {
                return;
            }
            let b = CgroupContainment::new_owner();

            // Spawn each child DIRECTLY (not via spawn_enrolled, which would
            // append --cascade-group and make plain `sleep` exit at once), then
            // move it INTO its owner's cgroup via register_pid.
            let mut cmd_a = Command::new("sleep");
            cmd_a.arg("60");
            let mut child_a = cmd_a.spawn().expect("spawn sleep a");
            let pid_a = child_a.id() as i32;
            a.register_pid(pid_a);

            let mut cmd_b = Command::new("sleep");
            cmd_b.arg("60");
            let mut child_b = cmd_b.spawn().expect("spawn sleep b");
            let pid_b = child_b.id() as i32;
            b.register_pid(pid_b);

            // Both children must be alive and enrolled before we kill anything.
            assert!(
                child_a.try_wait().expect("try_wait a").is_none(),
                "child A (pid {pid_a}) should be alive before kill_all"
            );
            assert!(
                child_b.try_wait().expect("try_wait b").is_none(),
                "child B (pid {pid_b}) should be alive before kill_all"
            );

            // Kill only turn A.
            a.kill_all().expect("kill_all a");
            std::thread::sleep(std::time::Duration::from_millis(200));

            // Reap A: it must be dead.
            let _ = child_a.wait();
            let alive_a = unsafe { libc::kill(pid_a, 0) };
            assert_eq!(
                alive_a, -1,
                "kill_all on containment A should have killed its own child (pid {pid_a})"
            );

            // B must still be alive — this FAILS on the old code, which shared
            // one `gait-{pid}` cgroup dir between both owners.
            assert!(
                child_b.try_wait().expect("try_wait b").is_none(),
                "kill_all on containment A must NOT kill containment B's child (pid {pid_b})"
            );

            // Clean up B.
            b.kill_all().expect("kill_all b");
            let _ = child_b.wait();
        }

        /// Regression: two owner containments in one process must not share a
        /// cgroup directory name (the old code named them `gait-{pid}`).
        #[test]
        fn linux_owner_cgroup_names_are_unique() {
            let a = CgroupContainment::new_owner();
            let b = CgroupContainment::new_owner();
            // Without a writable cgroup v2 the containment degrades to pgid mode
            // and there is no directory to compare.
            let (Some(dir_a), Some(dir_b)) = (a.cgroup_dir.clone(), b.cgroup_dir.clone()) else {
                return;
            };
            assert_ne!(
                dir_a, dir_b,
                "two owner containments in one process must get distinct cgroup dirs"
            );
        }

        // ── cgroup ancestor / migration / removal helpers (pending impl) ──────

        #[test]
        fn common_ancestor_of_session_scope_and_user_service_dir_is_the_user_slice() {
            let own = "/user.slice/user-1001.slice/session-3.scope";
            let dest = "/user.slice/user-1001.slice/user@1001.service/gait-1-0";
            assert_eq!(
                common_cgroup_ancestor(own, dest),
                "/user.slice/user-1001.slice"
            );
        }

        #[test]
        fn common_ancestor_in_the_same_subtree_is_the_deepest_shared_dir() {
            assert_eq!(common_cgroup_ancestor("/a/b/c", "/a/b/d/e"), "/a/b");
            assert_eq!(common_cgroup_ancestor("/a/b", "/a/b/c"), "/a/b");
        }

        #[test]
        fn common_ancestor_of_unrelated_paths_is_the_root() {
            assert_eq!(common_cgroup_ancestor("/a/b", "/c/d"), "/");
            // Comparison is per component: "bc" != "b".
            assert_eq!(common_cgroup_ancestor("/a/bc", "/a/b"), "/a");
        }

        #[test]
        fn migration_allowed_asks_the_closure_about_the_common_ancestor() {
            use std::cell::RefCell;

            let own = "/user.slice/user-1001.slice/session-3.scope";
            let dest = "/user.slice/user-1001.slice/user@1001.service/gait-1-0";

            let seen = RefCell::new(String::new());
            let allowed = migration_allowed(own, dest, |path| {
                *seen.borrow_mut() = path.to_string();
                false
            });
            assert!(!allowed);
            assert_eq!(
                seen.into_inner(),
                "/user.slice/user-1001.slice",
                "writable must be consulted with the common ancestor"
            );

            assert!(migration_allowed(own, dest, |_| true));
        }

        #[test]
        fn remove_cgroup_dir_retries_then_gives_up() {
            let dir = std::env::temp_dir().join(format!(
                "gait-sandbox-retry-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            // A file inside makes remove_dir fail every time.
            std::fs::write(dir.join("occupied"), b"no").expect("write blocker");

            let start = std::time::Instant::now();
            let removed =
                remove_cgroup_dir_with_retry(&dir, 3, std::time::Duration::from_millis(5));
            let elapsed = start.elapsed();

            assert!(
                !removed,
                "remove_dir must fail while the blocker file exists"
            );
            assert!(
                elapsed >= std::time::Duration::from_millis(10),
                "two inter-attempt pauses (>= 10ms) expected, took {elapsed:?}"
            );

            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn remove_cgroup_dir_succeeds_on_an_empty_dir_and_when_already_gone() {
            let dir = std::env::temp_dir().join(format!(
                "gait-sandbox-ok-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");

            assert!(
                remove_cgroup_dir_with_retry(&dir, 3, std::time::Duration::from_millis(5)),
                "empty dir must be removed on the first attempt"
            );
            assert!(
                remove_cgroup_dir_with_retry(&dir, 3, std::time::Duration::from_millis(5)),
                "an already-removed dir counts as success"
            );
        }

        #[test]
        fn a_subagent_kill_spares_the_parent_a_sibling_and_its_own_spine() {
            let Some(owner) = owner_for_mode(true) else {
                return;
            };
            let dir = test_dir();
            let script = " : > \"$READY\"; sleep 30";
            let mut owner_child = enrolled_script(&owner, script, &dir.join("owner"), None);
            let group_a = owner.subagent_group().expect("group A");
            let group_b = owner.subagent_group().expect("group B");
            let mut spine_cmd_a = Command::new("sleep");
            spine_cmd_a.arg("30");
            let mut spine_a = owner.spawn_enrolled(spine_cmd_a).expect("spine A");
            let mut spine_cmd_b = Command::new("sleep");
            spine_cmd_b.arg("30");
            let mut spine_b = owner.spawn_enrolled(spine_cmd_b).expect("spine B");
            std::fs::write(
                format!("{}/cgroup.procs", group_a.handle().unwrap()),
                spine_a.id().to_string(),
            )
            .unwrap();
            std::fs::write(
                format!("{}/cgroup.procs", group_b.handle().unwrap()),
                spine_b.id().to_string(),
            )
            .unwrap();
            let child_a = CgroupContainment::new_inherited(group_a.handle().unwrap().to_owned());
            let child_b = CgroupContainment::new_inherited(group_b.handle().unwrap().to_owned());
            let mut work_a = enrolled_script(&child_a, script, &dir.join("a"), None);
            let mut work_b = enrolled_script(&child_b, script, &dir.join("b"), None);
            wait_ready(&dir.join("owner"));
            wait_ready(&dir.join("a"));
            wait_ready(&dir.join("b"));
            child_a.kill_all().expect("kill A");
            assert!(wait_dead(&mut work_a, Duration::from_secs(2)).is_some());
            std::thread::sleep(Duration::from_millis(100));
            assert!(owner_child.try_wait().expect("owner wait").is_none());
            assert!(spine_a.try_wait().expect("spine A wait").is_none());
            assert!(spine_b.try_wait().expect("spine B wait").is_none());
            assert!(work_b.try_wait().expect("work B wait").is_none());
            owner.kill_all().expect("kill owner");
            kill_and_wait(&mut owner_child);
            kill_and_wait(&mut spine_a);
            kill_and_wait(&mut spine_b);
            kill_and_wait(&mut work_b);
            std::fs::remove_dir_all(dir).ok();
        }

        #[test]
        fn the_owner_kill_reaches_a_nested_subagent_at_depth_two() {
            let Some(owner) = owner_for_mode(true) else {
                return;
            };
            let dir = test_dir();
            let group = owner.subagent_group().expect("group");
            let child = CgroupContainment::new_inherited(group.handle().unwrap().to_owned());
            let nested = child.subagent_group().expect("nested group");
            let grandchild = CgroupContainment::new_inherited(nested.handle().unwrap().to_owned());
            let mut work = enrolled_script(
                &grandchild,
                ": > \"$READY\"; sleep 30",
                &dir.join("ready"),
                None,
            );
            wait_ready(&dir.join("ready"));
            let cgroup = std::fs::read_to_string(format!("/proc/{}/cgroup", work.id()))
                .expect("proc cgroup");
            assert!(cgroup.contains(group.handle().unwrap().rsplit('/').next().unwrap()));
            owner.kill_all().expect("kill owner");
            assert!(wait_dead(&mut work, Duration::from_secs(2)).is_some());
            std::fs::remove_dir_all(dir).ok();
        }

        #[test]
        fn a_subagent_stop_sends_sigterm_first_to_its_own_work_only() {
            let Some(owner) = owner_for_mode(true) else {
                return;
            };
            let dir = test_dir();
            let script = "trap 'echo got > \"$MARK\"; exit 0' TERM; : > \"$READY\"; sleep 30";
            let mut owner_child = enrolled_script(
                &owner,
                script,
                &dir.join("owner-ready"),
                Some(&dir.join("owner-mark")),
            );
            wait_ready(&dir.join("owner-ready"));
            let group = owner.subagent_group().expect("group");
            let child = CgroupContainment::new_inherited(group.handle().unwrap().to_owned());
            let mut work = enrolled_script(
                &child,
                script,
                &dir.join("work-ready"),
                Some(&dir.join("work-mark")),
            );
            wait_ready(&dir.join("work-ready"));
            child.stop().expect("stop child");
            assert!(wait_dead(&mut work, Duration::from_secs(2)).is_some());
            assert!(dir.join("work-mark").exists());
            assert!(!dir.join("owner-mark").exists());
            assert!(owner_child.try_wait().expect("owner wait").is_none());
            owner.kill_all().expect("kill owner");
            kill_and_wait(&mut owner_child);
            std::fs::remove_dir_all(dir).ok();
        }

        #[test]
        fn dropping_the_subagent_group_kills_leftovers_and_removes_the_directories() {
            let Some(owner) = owner_for_mode(true) else {
                return;
            };
            let dir = test_dir();
            let group = owner.subagent_group().expect("group");
            let n_path = std::path::PathBuf::from(group.handle().unwrap());
            let child = CgroupContainment::new_inherited(group.handle().unwrap().to_owned());
            let mut work =
                enrolled_script(&child, ": > \"$READY\"; sleep 30", &dir.join("ready"), None);
            wait_ready(&dir.join("ready"));
            drop(group);
            assert!(wait_dead(&mut work, Duration::from_secs(2)).is_some());
            assert!(!n_path.exists());
            owner.kill_all().ok();
            std::fs::remove_dir_all(dir).ok();
        }

        #[test]
        fn a_detached_spawn_from_a_subagent_leaves_the_owners_tree() {
            let Some(owner) = owner_for_mode(true) else {
                return;
            };
            let dir = test_dir();
            let group = owner.subagent_group().expect("group");
            let group_path = PathBuf::from(group.handle().unwrap());
            let detached_path = PathBuf::from(format!(
                "{}-detached-{}",
                detached_base(&group_path.join(SUBAGENT_WORK)).display(),
                std::process::id()
            ));
            let _dirs = DirCleanup(vec![detached_path.clone(), group_path]);
            let child = CgroupContainment::new_inherited(group.handle().unwrap().to_owned());
            let mut detached_cmd = Command::new("sh");
            detached_cmd.arg("-c").arg("exec sleep 30");
            let (detached, pid) = child.spawn_detached(detached_cmd).expect("detached");
            let mut child_cleanup = ChildCleanup(Some(detached));
            assert!(detached_path.exists());
            let proc_cgroup =
                std::fs::read_to_string(format!("/proc/{pid}/cgroup")).expect("proc cgroup");
            let owner_handle = owner.handle().unwrap();
            let owner_name = owner_handle.rsplit('/').next().unwrap();
            assert!(proc_cgroup.contains(&format!("{owner_name}-detached-")));
            assert!(!proc_cgroup.contains(&format!("{owner_name}/")));
            owner.kill_all().expect("kill owner");
            std::thread::sleep(Duration::from_millis(200));
            assert!(child_cleanup
                .0
                .as_mut()
                .expect("detached child")
                .try_wait()
                .expect("detached wait")
                .is_none());
            std::fs::remove_dir_all(dir).ok();
        }

        #[test]
        fn supervisor_survives_the_turns_teardown() {
            for cgroup in [true, false] {
                let Some(turn) = owner_for_mode(cgroup) else {
                    continue;
                };
                let mut hand_cmd = Command::new("sleep");
                hand_cmd.arg("30");
                let mut hand = ChildCleanup(Some(turn.spawn_enrolled(hand_cmd).expect("hand")));
                let mut supervisor_cmd = Command::new("sleep");
                supervisor_cmd.arg("30");
                let (supervisor, _) = turn.spawn_detached(supervisor_cmd).expect("supervisor");
                let mut supervisor = ChildCleanup(Some(supervisor));
                turn.kill_all().expect("teardown");
                std::thread::sleep(Duration::from_millis(200));
                assert!(
                    hand.0
                        .as_mut()
                        .unwrap()
                        .try_wait()
                        .map_or(true, |s| s.is_some()),
                    "cgroup={cgroup}: the turn's own process is killed"
                );
                assert!(
                    supervisor
                        .0
                        .as_mut()
                        .unwrap()
                        .try_wait()
                        .expect("wait")
                        .is_none(),
                    "cgroup={cgroup}: the detached one is not"
                );
            }
        }

        #[test]
        fn spawn_enrolled_places_the_process_in_the_group_without_a_flag() {
            let Some(owner) = owner_for_mode(true) else {
                return;
            };
            let dir = test_dir();
            let args = dir.join("args");
            let ready = dir.join("ready");
            let mut cmd = Command::new("sh");
            cmd.arg("-c")
                .arg("echo \"$@\" > \"$ARGS\"; : > \"$READY\"; sleep 30")
                .arg("sh")
                .env("ARGS", &args)
                .env("READY", &ready);
            let mut child = owner.spawn_enrolled(cmd).expect("spawn");
            wait_ready(&ready);
            assert!(std::fs::read_to_string(&args)
                .expect("args")
                .trim()
                .is_empty());
            let procs =
                std::fs::read_to_string(format!("{}/cgroup.procs", owner.handle().unwrap()))
                    .expect("procs");
            assert!(procs.lines().any(|p| p.trim() == child.id().to_string()));
            owner.kill_all().ok();
            kill_and_wait(&mut child);
            std::fs::remove_dir_all(dir).ok();
        }

        #[test]
        fn detached_base_strips_subagent_work_pairs() {
            assert_eq!(
                detached_base(std::path::Path::new("/a/gait-1-0")),
                std::path::PathBuf::from("/a/gait-1-0")
            );
            assert_eq!(
                detached_base(std::path::Path::new("/a/gait-1-0/subagent-2-1/work")),
                std::path::PathBuf::from("/a/gait-1-0")
            );
            assert_eq!(
                detached_base(std::path::Path::new(
                    "/a/gait-1-0/subagent-2-1/work/subagent-3-0/work"
                )),
                std::path::PathBuf::from("/a/gait-1-0")
            );
            assert_eq!(
                detached_base(std::path::Path::new(
                    "/a/gait-1-0-detached-3/subagent-4-0/work"
                )),
                std::path::PathBuf::from("/a/gait-1-0-detached-3")
            );
            assert_eq!(
                detached_base(std::path::Path::new("/a/work")),
                std::path::PathBuf::from("/a/work")
            );
        }

        #[tokio::test]
        async fn a_dead_parent_at_startup_kills_the_parents_group() {
            let Some(owner) = owner_for_mode(true) else {
                return;
            };
            let dir = test_dir();
            let mut creator = Command::new("true").spawn().expect("spawn creator");
            let creator_pid = creator.id();
            creator.wait().expect("wait creator");

            let subagent =
                owner.handle().unwrap().to_owned() + &format!("/subagent-{creator_pid}-0");
            std::fs::create_dir_all(format!("{subagent}/work")).expect("create subagent");
            let mut sleeper =
                enrolled_script(&owner, ": > \"$READY\"; sleep 30", &dir.join("ready"), None);
            wait_ready(&dir.join("ready"));

            let containment = establish_linux(Some(subagent));
            assert!(wait_dead(&mut sleeper, Duration::from_secs(2)).is_some());
            owner.kill_all().expect("kill owner");
            kill_and_wait(&mut sleeper);
            drop(containment);
            std::fs::remove_dir_all(dir).ok();
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn the_nested_watch_kills_the_parents_group_when_the_group_creator_exits() {
            let Some(owner) = owner_for_mode(true) else {
                return;
            };
            let dir = test_dir();
            let mut creator = Command::new("sleep")
                .arg("30")
                .spawn()
                .expect("spawn creator");
            let subagent =
                owner.handle().unwrap().to_owned() + &format!("/subagent-{}-0", creator.id());
            std::fs::create_dir_all(format!("{subagent}/work")).expect("create subagent");
            let mut sleeper =
                enrolled_script(&owner, ": > \"$READY\"; sleep 30", &dir.join("ready"), None);
            wait_ready(&dir.join("ready"));

            let containment = establish_linux(Some(subagent));
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(sleeper.try_wait().expect("try_wait sleeper").is_none());
            kill_and_wait(&mut creator);

            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                if sleeper.try_wait().expect("try_wait sleeper").is_some() {
                    break;
                }
                assert!(tokio::time::Instant::now() < deadline, "sleeper survived");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            owner.kill_all().expect("kill owner");
            kill_and_wait(&mut sleeper);
            drop(containment);
            std::fs::remove_dir_all(dir).ok();
        }

        #[tokio::test]
        async fn the_kill_fallback_reaches_nested_groups() {
            let Some(owner) = owner_for_mode(true) else {
                return;
            };
            let dir = test_dir();
            let group = owner.subagent_group().expect("subagent group");
            let child = CgroupContainment::new_inherited(group.handle().unwrap().to_owned());
            let mut sleeper =
                enrolled_script(&child, ": > \"$READY\"; sleep 30", &dir.join("ready"), None);
            wait_ready(&dir.join("ready"));
            kill_members(&owner.cgroup_dir.clone().unwrap());
            assert!(wait_dead(&mut sleeper, Duration::from_secs(2)).is_some());
            owner.kill_all().expect("kill owner");
            kill_and_wait(&mut sleeper);
            std::fs::remove_dir_all(dir).ok();
        }

        #[tokio::test]
        async fn a_subagents_drop_does_not_wait_for_its_detached_peer() {
            let Some(owner) = owner_for_mode(true) else {
                return;
            };
            let group = owner.subagent_group().expect("subagent group");
            let child = CgroupContainment::new_inherited(group.handle().unwrap().to_owned());
            let mut cmd = Command::new("sleep");
            cmd.arg("30");
            let (mut peer, _) = child.spawn_detached(cmd).expect("spawn detached peer");
            let detached_dir = std::path::PathBuf::from(format!(
                "{}-detached-{}",
                detached_base(std::path::Path::new(&owner.handle().unwrap())).display(),
                std::process::id()
            ));
            let started = Instant::now();
            drop(child);
            assert!(
                started.elapsed() < Duration::from_millis(500),
                "dropping subagent waited for detached peer"
            );
            assert!(peer.try_wait().expect("try_wait peer").is_none());
            kill_and_wait(&mut peer);
            assert!(remove_cgroup_dir_with_retry(
                &detached_dir,
                20,
                Duration::from_millis(50)
            ));
            owner.kill_all().expect("kill owner");
        }
    }
}

/// Integration test: brain becomes group leader; hand joins the same group.
/// Asserts `getpgid(hand_pid) == getpgid(brain_pid)` via `libc::getpgid`.
#[cfg(target_os = "macos")]
#[test]
fn brain_and_hand_share_process_group() {
    let g = establish(None);

    // Spawn "brain" (first enrolled = group leader via setpgid(0,0)).
    let mut brain_cmd = std::process::Command::new("sleep");
    brain_cmd.arg("5");
    g.configure_enrolled(&mut brain_cmd)
        .expect("configure brain");
    let mut brain = brain_cmd.spawn().expect("spawn brain");
    let brain_pid = brain.id() as i32;
    g.register_pid(brain_pid);

    // Spawn "hand" (joins brain's group).
    let mut hand_cmd = std::process::Command::new("sleep");
    hand_cmd.arg("5");
    g.configure_enrolled(&mut hand_cmd).expect("configure hand");
    let mut hand = hand_cmd.spawn().expect("spawn hand");
    let hand_pid = hand.id() as i32;
    g.register_pid(hand_pid);

    // Verify both are in the same process group.
    let brain_pgid = unsafe { libc::getpgid(brain_pid) };
    let hand_pgid = unsafe { libc::getpgid(hand_pid) };
    assert!(brain_pgid > 0, "brain_pgid must be positive");
    assert_eq!(
        brain_pgid, hand_pgid,
        "brain and hand must share a process group"
    );

    // Clean up.
    g.kill_all().expect("kill_all");
    let _ = brain.wait();
    let _ = hand.wait();
}

#[cfg(target_os = "macos")]
#[test]
fn kill_all_is_noop_before_any_child() {
    let g = establish(None);
    assert!(g.kill_all().is_ok()); // pgid 0 → must NOT killpg(0) (our own group!)
}

#[cfg(target_os = "macos")]
#[test]
fn inherited_group_does_not_kill() {
    let g = establish(Some("424242".into()));
    // a subagent inheriting the parent's group must never killpg it
    assert!(g.kill_all().is_ok()); // inherited=true → no killpg
}

/// Regression: the spine teardown reaps the brain via `kill_all()`'s blocking
/// `waitpid`, NOT tokio's `child.wait()` (whose macOS kqueue `EVFILT_PROC` never
/// fires for an already-exited pid → infinite hang). This locks in that
/// `kill_all()` reaps an ALREADY-EXITED owned child promptly and idempotently.
#[cfg(target_os = "macos")]
#[test]
fn kill_all_reaps_already_exited_child_without_hanging() {
    let g = establish(None);
    let mut cmd = std::process::Command::new("true"); // exits 0 immediately
    g.configure_enrolled(&mut cmd).expect("configure");
    let child = cmd.spawn().expect("spawn true");
    let pid = child.id() as i32;
    g.register_pid(pid);
    // std::process::Child does not reap on drop and stdio is inherited (no fds),
    // so a plain drop leaks nothing — kill_all owns the reap.
    drop(child);

    // Let it become a zombie (exited, unreaped) — the wedging condition.
    std::thread::sleep(std::time::Duration::from_millis(250));

    // Run kill_all on a worker thread and bound the wait: a hang shows up as a
    // recv timeout (hard test failure) instead of blocking the suite forever.
    let (tx, rx) = std::sync::mpsc::channel();
    let gc = g.clone();
    let h = std::thread::spawn(move || {
        let _ = tx.send(gc.kill_all());
    });
    let res = rx.recv_timeout(std::time::Duration::from_secs(5));
    assert!(
        res.is_ok(),
        "kill_all hung reaping an already-exited child (no result within 5s)"
    );
    res.unwrap().expect("kill_all returned an error");
    h.join().ok();

    // Reaped: a second waitpid returns ECHILD (no zombie leak).
    let r = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
    assert_eq!(r, -1, "child should already be reaped by kill_all (ECHILD)");

    // Idempotent: a second kill_all is a clean no-op.
    assert!(g.kill_all().is_ok());
}

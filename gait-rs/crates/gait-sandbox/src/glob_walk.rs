//! Depth-first walk that turns deny globs into exact paths for Landlock.
//!
//! Landlock has no name or wildcard rules, so a `**/.env` deny is enforced by
//! walking the granted trees at seal time and collecting every path the globs
//! match; the matches are then carved out like any exact deny. The walk never
//! follows symlinks and skips directories that are known to be large and free
//! of the secret shapes these globs target.
//!
//! Anchored globs (an absolute literal prefix, no `**`) never cause a tree
//! walk: they are expanded segment by segment from the prefix directory,
//! listing only as deep as the pattern has segments.

use std::error::Error;
use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Instant;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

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

/// Why one expansion failed. Both variants are loud: the call fails before
/// any command runs; there is never a silent skip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalkError {
    /// The walk of one root hit its entry or time cap.
    Capped(WalkCapHit),
    /// A directory the walk could not list equals or contains a walk root
    /// (the codebase, the gait dir or a granted readable/writable entry).
    /// Denying it wholesale would take the grant away and break the shell,
    /// so instead of silently narrowing the policy the call fails loudly,
    /// naming the directory.
    UnlistableRoot { dir: PathBuf },
}

impl fmt::Display for WalkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WalkError::Capped(hit) => hit.fmt(f),
            WalkError::UnlistableRoot { dir } => write!(
                f,
                "name-deny walk could not list directory {dir}, which contains a \
                 granted root; denying it would take the grant away — narrow the \
                 scope's readable/writable roots or drop the deny glob",
                dir = dir.display()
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

/// What one expansion produced. `denied` holds exact paths to carve out;
/// `unlistable` holds directories the walk could not list, which are denied
/// wholesale (nothing inside them is reachable by name, so denying the
/// directory itself is fail-closed) — this does not fail the call.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Expansion {
    pub denied: Vec<PathBuf>,
    pub unlistable: Vec<PathBuf>,
}

impl Expansion {
    fn push_denied(&mut self, path: PathBuf) {
        self.denied.push(path);
    }
}

/// A serialisable walk result, so the pre-seal walk of the stable roots can be
/// cached in a file and served from it for the rest of the session. It is the
/// part of [`Expansion`] that survives a round trip (denied paths and
/// unlistable dirs); `denied` and `unlistable` are kept sorted, so a cached
/// result compares equal to a fresh one.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalkResult {
    pub denied: Vec<PathBuf>,
    pub unlistable: Vec<PathBuf>,
}

impl From<Expansion> for WalkResult {
    fn from(exp: Expansion) -> Self {
        WalkResult {
            denied: exp.denied,
            unlistable: exp.unlistable,
        }
    }
}

impl From<WalkResult> for Expansion {
    fn from(res: WalkResult) -> Self {
        Expansion {
            denied: res.denied,
            unlistable: res.unlistable,
        }
    }
}

/// Split the walk roots into `(stable, fresh)`.
///
/// A root is stable only if, after canonicalising, it is not equal to, not an
/// ancestor of and not a descendant of ANY of the fresh-guard paths. The
/// caller must pass as guards every path whose contents a sealed call of ANY
/// tool in the session could change — not only the current call's writable
/// paths: the scope's writables, the configured writable grants of the
/// sandbox config (expanded the same way the shell tool's scope is built from
/// them: `~/` -> home, `$CODEBASE` -> codebase), the codebase, the gait dir,
/// /tmp and the per-call TMPDIR's parent. A stable root is served from the
/// session's walk cache; every other root is walked fresh each call, exactly
/// as before.
///
/// A root that cannot be canonicalised is FRESH, never stable and never
/// cached: falling back to the uncanonicalised path would let a root that
/// does not exist yet be cached as an empty walk, hiding everything that
/// appears inside it later (fail closed).
pub fn stable_roots(roots: &[PathBuf], writable_like: &[PathBuf]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let canon = |p: &Path| p.canonicalize().ok();
    let guards: Vec<PathBuf> = writable_like.iter().filter_map(|p| canon(p)).collect();
    let mut stable = Vec::new();
    let mut fresh = Vec::new();
    for root in roots {
        match canon(root) {
            // Unresolvable root: fresh, never cached (fail closed).
            None => fresh.push(root.clone()),
            Some(rc) => {
                let is_stable = rc != Path::new("/")
                    && guards
                        .iter()
                        .all(|g| rc != *g && !rc.starts_with(g) && !g.starts_with(&rc));
                if is_stable {
                    stable.push(rc);
                } else {
                    fresh.push(root.clone());
                }
            }
        }
    }
    (stable, fresh)
}

/// The file name for one walk-cache entry: `walk-cache-<hash of key>.json`.
/// Calls of different tools have different stable roots, so they must not
/// share one cache file (they would overwrite each other's entry and the
/// cache would thrash). The key stored inside the file is still checked on
/// load, so a hash collision only costs a rebuild, never a wrong result.
/// Any deterministic hash already in the dependency tree will do; this one
/// is FNV-1a 64.
pub fn cache_file_name(key: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in key.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("walk-cache-{hash:016x}.json")
}

/// The cache key: the stable root list (sorted, `root:`-prefixed) and the
/// sorted compiled deny pattern strings of the read side (`r:`-prefixed) and
/// the write side (`w:`-prefixed), kept in separate groups so that
/// read=[A]/write=[B] and read=[B]/write=[A] cannot collide, plus the walk
/// limits. Anything that changes what the walk would produce changes the key.
pub fn walk_cache_key(
    stable_roots: &[PathBuf],
    read_patterns: &[String],
    write_patterns: &[String],
    limits: &WalkLimits,
) -> String {
    let mut roots: Vec<String> = stable_roots
        .iter()
        .map(|p| format!("root:{}", p.to_string_lossy()))
        .collect();
    roots.sort();
    roots.dedup();
    let mut reads: Vec<String> = read_patterns.iter().map(|p| format!("r:{p}")).collect();
    reads.sort();
    reads.dedup();
    let mut writes: Vec<String> = write_patterns.iter().map(|p| format!("w:{p}")).collect();
    writes.sort();
    writes.dedup();
    format!(
        "walk-v1|{}\u{1e}{}\u{1e}{}|{}/{}",
        roots.join("\u{1f}"),
        reads.join("\u{1f}"),
        writes.join("\u{1f}"),
        limits.max_entries,
        limits.max_millis
    )
}
/// The walk-cache file format: the key the entry was built under plus the
/// walk result. A key mismatch or any deserialisation failure is a miss.
#[derive(Debug, Serialize, Deserialize)]
struct CachedWalk {
    key: String,
    roots: usize,
    /// Unix seconds when the walk was built; an entry older than the max age
    /// is a miss (a missing field reads as 0, so it is always expired).
    #[serde(default)]
    built_unix_secs: u64,
    result: WalkResult,
}

/// How long a cached walk may serve calls. The cache is per session and
/// sessions can live for days; a tree changed by something the hand does not
/// see (an unlock grant of another run, a bind mount, another process) is
/// picked up at the next rebuild, so staleness is bounded by this age.
pub const WALK_CACHE_MAX_AGE_SECS: u64 = 600;

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The file in a session dir that lists the write grants the user made
/// there (one JSON path per line, append only, never shrinks).
pub const WALK_GUARDS_FILE: &str = "walk-guards.json";

/// Record `paths` (directories a sealed shell may now write into through an
/// unlock grant) so that EVERY tool's hand treats any tree holding or inside
/// them as fresh for the rest of the session, and no cache entry that still
/// includes them is used. Append only: the list never shrinks, because a
/// detached process can keep writing after its grant ends. Returns false when
/// the file could not be written.
pub fn record_write_guards(session_dir: &Path, paths: &[PathBuf]) -> bool {
    use std::io::Write;
    if paths.is_empty() {
        return true;
    }
    if std::fs::create_dir_all(session_dir).is_err() {
        return false;
    }
    let known = read_write_guards(session_dir).unwrap_or_default();
    let mut text = String::new();
    for p in paths {
        if !known.contains(p) {
            match serde_json::to_string(p) {
                Ok(line) => {
                    text.push_str(&line);
                    text.push('\n');
                }
                Err(_) => return false,
            }
        }
    }
    if text.is_empty() {
        return true;
    }
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(session_dir.join(WALK_GUARDS_FILE))
    {
        Ok(mut f) => f.write_all(text.as_bytes()).is_ok(),
        Err(_) => false,
    }
}

/// The recorded write guards of a session. A missing file is no guards; a
/// file that cannot be read or parsed is an error, and the caller must treat
/// every root as fresh (fail closed).
pub fn read_write_guards(session_dir: &Path) -> Result<Vec<PathBuf>, ()> {
    let text = match std::fs::read_to_string(session_dir.join(WALK_GUARDS_FILE)) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(()),
    };
    let mut out = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        match serde_json::from_str::<PathBuf>(line) {
            Ok(p) => out.push(p),
            Err(_) => return Err(()),
        }
    }
    Ok(out)
}

/// What one [`load_or_build`] call did: `Built` on a miss (with the build
/// time for the note line) or `Hit` when the cached file served the walk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheOutcome {
    Built { roots: usize, millis: u128 },
    Hit { roots: usize },
}

/// Serve the walk of the stable roots from the session cache file, or build it
/// fresh and write the cache. On a miss, `build` runs (a cap hit inside it
/// fails the call loudly, as today); the result is written to a temp file in
/// the same directory and renamed into place, so parallel callers see a whole
/// file or none. A cache that cannot be read or written is NEVER an error and
/// NEVER a skipped walk: the walk just runs fresh and the caller carries on.
pub fn load_or_build(
    cache_path: &Path,
    key: &str,
    stable_root_count: usize,
    build: impl FnOnce() -> Result<WalkResult, WalkError>,
) -> Result<(WalkResult, CacheOutcome), WalkError> {
    load_or_build_aged(cache_path, key, stable_root_count, WALK_CACHE_MAX_AGE_SECS, build)
}

/// [`load_or_build`] with an explicit max age in seconds: an entry built
/// `max_age_secs` or more ago is a miss.
pub fn load_or_build_aged(
    cache_path: &Path,
    key: &str,
    stable_root_count: usize,
    max_age_secs: u64,
    build: impl FnOnce() -> Result<WalkResult, WalkError>,
) -> Result<(WalkResult, CacheOutcome), WalkError> {
    if let Ok(text) = std::fs::read_to_string(cache_path) {
        if let Ok(cached) = serde_json::from_str::<CachedWalk>(&text) {
            // A build stamp in the future (the clock moved back) is a miss.
            let now = unix_secs();
            if cached.key == key
                && cached.built_unix_secs <= now
                && now - cached.built_unix_secs < max_age_secs
            {
                return Ok((
                    cached.result,
                    CacheOutcome::Hit {
                        roots: cached.roots,
                    },
                ));
            }
        }
    }
    let start = Instant::now();
    let result = build()?;
    // Best-effort write: a failure to cache is not a failure to walk. The
    // result is written to a temp file and renamed, so a reader never sees a
    // half-written cache.
    if let Some(dir) = cache_path.parent() {
        if std::fs::create_dir_all(dir).is_ok() {
            let tmp = dir.join(format!(
                ".walk-cache-tmp-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            let text = serde_json::to_string(&CachedWalk {
                key: key.to_string(),
                roots: stable_root_count,
                built_unix_secs: unix_secs(),
                result: result.clone(),
            });
            let renamed = match text {
                Ok(text) => {
                    std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, cache_path).is_ok()
                }
                Err(_) => false,
            };
            if !renamed && tmp.exists() && std::fs::remove_file(&tmp).is_err() {
                // A leftover temp file in the session dir is harmless.
            }
        }
    }
    Ok((
        result.clone(),
        CacheOutcome::Built {
            roots: stable_root_count,
            millis: start.elapsed().as_millis(),
        },
    ))
}

/// The patterns among `globs` that [`expand_name_denies`] walks the tree for
/// (the non-anchored ones), sorted. Two glob lists with the same result here
/// give the same tree walk, so a caller can walk once for both.
pub fn tree_walk_patterns(globs: &[DenyGlob]) -> Vec<String> {
    let mut v: Vec<String> = globs
        .iter()
        .filter(|g| !is_anchored(g.pattern()))
        .map(|g| g.pattern().to_string())
        .collect();
    v.sort();
    v
}

/// Drop every walk root that is the home directory or contains it.
///
/// A deny glob such as `**/.env*` can only be turned into exact paths by
/// walking, and a walk of the home directory (millions of entries on a
/// build host) costs tens of seconds on every sealed call. Roots strictly
/// inside the home (the codebase, the gait dir, a project the user granted)
/// are still walked. A secret that sits outside the walked roots is covered
/// only by the anchored globs (`~/.ssh/**` and the like), which are expanded
/// without a tree walk.
pub fn without_home_roots(roots: Vec<PathBuf>) -> (Vec<PathBuf>, Vec<PathBuf>) {
    match NativePlatform.home_dir() {
        Some(home) => without_home_roots_for(&home, roots),
        None => (roots, Vec::new()),
    }
}

/// Returns `(kept, dropped)`; the caller names every dropped root in a warning.
fn without_home_roots_for(home: &Path, roots: Vec<PathBuf>) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let home = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
    roots.into_iter().partition(|root| {
        let canon = root.canonicalize().unwrap_or_else(|_| root.clone());
        !home.starts_with(&canon)
    })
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

/// An anchored glob: it has a literal absolute first segment (not `**/`).
/// Such a glob is expanded from its literal prefix directory, never by
/// walking the trees.
fn is_anchored(pattern: &str) -> bool {
    !pattern.starts_with("**/")
}

fn has_meta(segment: &str) -> bool {
    segment.contains(['*', '?', '['])
}

/// The literal prefix of an anchored pattern: the `/`-separated segments
/// before the first one containing a metacharacter, with a trailing `/**`
/// stripped first. The caller canonicalises it.
fn anchored_prefix(pattern: &str) -> PathBuf {
    let base = match pattern.strip_suffix("/**") {
        Some(dir) if !dir.is_empty() => dir,
        _ => pattern,
    };
    let comps: Vec<&str> = base.split('/').collect();
    let split = comps
        .iter()
        .position(|c| has_meta(c))
        .unwrap_or(comps.len());
    PathBuf::from(comps[..split].join("/"))
}

/// Fail closed when an unlistable directory would take a grant away: if it
/// equals or contains any walk root, denying it wholesale would remove the
/// codebase, the gait dir or a granted tree from the seal and break the
/// shell. In that case the whole call fails loudly instead.
fn check_unlistable(unlistable: &[PathBuf], roots: &[PathBuf]) -> Result<(), WalkError> {
    for dir in unlistable {
        let canon = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
        for root in roots {
            if root == &canon || root.starts_with(&canon) {
                return Err(WalkError::UnlistableRoot { dir: dir.clone() });
            }
        }
    }
    Ok(())
}

/// Expand deny globs into exact paths by walking each root depth-first.
///
/// Only `**/`-prefixed globs are handled here (the tree walk is what gives
/// them their any-depth reach). Anchored globs are expanded by
/// [`expand_anchored`] instead. Symlinks are never followed. The skip-list
/// directories are not descended into. A matched path (file or directory) is
/// returned and a matched directory is not walked further. A directory that
/// cannot be listed (any `read_dir` error except NotFound) is returned in
/// `Expansion::unlistable` and denied wholesale by the caller — it does not
/// fail the walk, unless it contains a walk root (see
/// [`check_unlistable`]). Every root is walked (a root nested in another is
/// not skipped: the outer walk may pass it by through a skipped symlink).
/// The result is sorted and deduplicated.
pub fn expand_name_denies(
    globs: &[DenyGlob],
    roots: &[PathBuf],
    limits: &WalkLimits,
) -> Result<Expansion, WalkError> {
    let walk_globs: Vec<&DenyGlob> = globs.iter().filter(|g| !is_anchored(g.pattern())).collect();
    if walk_globs.is_empty() {
        return Ok(Expansion::default());
    }
    let home_skips = home_skip_paths();
    // Canonicalize where possible so "inside another root" is robust; keep the
    // original path when the root does not exist.
    let mut sorted: Vec<PathBuf> = roots.to_vec();
    sorted.sort();
    sorted.dedup();
    let mut out = Expansion::default();
    for root in sorted {
        let canon = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        walk_root(&canon, &walk_globs, &home_skips, limits, &mut out)?;
    }
    out.denied.sort();
    out.denied.dedup();
    out.unlistable.sort();
    out.unlistable.dedup();
    check_unlistable(&out.unlistable, roots)?;
    Ok(out)
}

fn cap_check(
    root: &Path,
    entries: usize,
    start: &Instant,
    limits: &WalkLimits,
) -> Result<(), WalkError> {
    if entries > limits.max_entries || start.elapsed().as_millis() as u64 > limits.max_millis {
        return Err(WalkError::Capped(WalkCapHit {
            root: root.to_path_buf(),
            entries,
            millis: start.elapsed().as_millis() as u64,
        }));
    }
    Ok(())
}

fn walk_root(
    root: &Path,
    globs: &[&DenyGlob],
    home_skips: &[PathBuf],
    limits: &WalkLimits,
    out: &mut Expansion,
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
            // Fail closed without failing the call: nothing inside an
            // unlistable directory is reachable by name, so denying the
            // directory itself covers everything beneath it.
            Err(_) => {
                out.unlistable.push(dir.clone());
                continue;
            }
        };
        // The file type comes from the directory entry itself (no stat per
        // entry); a type that cannot be read is retried with `symlink_metadata`.
        let mut children: Vec<(PathBuf, Option<std::fs::FileType>)> = Vec::new();
        for entry in rd {
            match entry {
                Ok(e) => {
                    let ft = e.file_type().ok();
                    children.push((e.path(), ft));
                }
                // A per-entry race with deletion: the entry is gone, skip it.
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                // Any other per-entry failure is the same fail-closed story:
                // deny the directory wholesale.
                Err(_) => {
                    out.unlistable.push(dir.clone());
                    children.clear();
                    break;
                }
            }
        }
        // No sort: the result is sorted and deduplicated by the caller.
        for (child, ft) in children {
            entries += 1;
            cap_check(root, entries, &start, limits)?;
            let ft = match ft {
                Some(ft) => ft,
                None => match std::fs::symlink_metadata(&child) {
                    Ok(meta) => meta.file_type(),
                    Err(_) => continue,
                },
            };
            if ft.is_symlink() {
                // A symlink is never followed. But a link whose own NAME
                // matches a deny glob (a link literally called `.env`) is
                // denied by name — the target path itself is what a Landlock
                // exact-deny carve-out covers, and the link must not be
                // silently skipped just because its target could contain
                // anything. Other symlinks stay skipped.
                if globs.iter().any(|g| g.matches(&child)) {
                    out.push_denied(child);
                }
                continue;
            }
            if is_skipped(&child, home_skips) {
                continue;
            }
            if globs.iter().any(|g| g.matches(&child)) {
                out.push_denied(child);
                // A matched directory is denied wholesale: do not walk it.
                continue;
            }
            if ft.is_dir() {
                stack.push(child);
            }
        }
    }
    Ok(())
}

/// Expand anchored deny globs (an absolute literal prefix, no `**`) without
/// walking the trees. The pattern's literal prefix is derived from
/// `DenyGlob::pattern()` (split on `/`, strip a trailing `/**`, take the
/// segments before the first one containing a metacharacter), canonicalised,
/// and every candidate is CONFIRMED with `DenyGlob::matches`, so this
/// expansion can never disagree with the matcher. A glob with no wildcard at
/// all is handled by checking existence. A prefix that does not exist yields
/// nothing. A prefix (or any listed directory) that cannot be listed is
/// added to `Expansion::unlistable` and denied wholesale; if such a
/// directory contains a walk root the call fails (see [`check_unlistable`]).
pub fn expand_anchored(
    globs: &[DenyGlob],
    roots: &[PathBuf],
    limits: &WalkLimits,
) -> Result<Expansion, WalkError> {
    let anchored: Vec<&DenyGlob> = globs.iter().filter(|g| is_anchored(g.pattern())).collect();
    if anchored.is_empty() {
        return Ok(Expansion::default());
    }
    let start = Instant::now();
    let mut entries: usize = 0;
    let mut out = Expansion::default();
    for g in anchored {
        let pattern = g.pattern();
        if !pattern.contains(['*', '?', '[']) {
            // No wildcard at all: existence check only.
            let p = PathBuf::from(pattern);
            if let Ok(canon) = std::fs::canonicalize(&p) {
                if g.matches(&canon) {
                    out.push_denied(canon);
                }
            }
            continue;
        }
        let prefix = anchored_prefix(pattern);
        let Some(base) = std::fs::canonicalize(&prefix).ok() else {
            // A prefix that does not exist yields nothing.
            continue;
        };
        let stripped = match pattern.strip_suffix("/**") {
            Some(dir) if !dir.is_empty() => dir,
            _ => pattern,
        };
        let comps: Vec<&str> = stripped.split('/').collect();
        let split = comps
            .iter()
            .position(|c| has_meta(c))
            .unwrap_or(comps.len());
        // Expand segment by segment from the canonicalised prefix. `current`
        // holds the candidate paths at the depth reached so far; non-meta
        // segments are joined without listing, meta segments list their
        // parent directories only one level deep.
        let mut current: Vec<PathBuf> = vec![base];
        for seg in &comps[split..] {
            let mut next: Vec<PathBuf> = Vec::new();
            if has_meta(seg) {
                let seg_pattern = glob::Pattern::new(seg);
                for dir in &current {
                    let rd = match std::fs::read_dir(dir) {
                        Ok(rd) => rd,
                        // A candidate that is a plain file (`~/.bashrc` under
                        // `~/*/*/docker/.env`) has nothing to list: it is not
                        // an unlistable directory, so it must not be denied
                        // wholesale.
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::NotFound | ErrorKind::NotADirectory
                            ) =>
                        {
                            continue
                        }
                        // Fail closed without failing the call: deny the
                        // unlistable directory wholesale.
                        Err(_) => {
                            out.unlistable.push(dir.clone());
                            continue;
                        }
                    };
                    for entry in rd {
                        let Ok(entry) = entry else {
                            continue;
                        };
                        let name = entry.file_name();
                        let matched = match &seg_pattern {
                            Ok(p) => p.matches_path_with(
                                Path::new(&name),
                                glob::MatchOptions {
                                    require_literal_separator: true,
                                    require_literal_leading_dot: false,
                                    case_sensitive: true,
                                },
                            ),
                            Err(_) => false,
                        };
                        if matched {
                            entries += 1;
                            cap_check(&prefix, entries, &start, limits)?;
                            next.push(dir.join(name));
                        }
                    }
                }
            } else {
                for dir in &current {
                    next.push(dir.join(seg));
                }
            }
            current = next;
        }
        // Confirm every candidate with the matcher itself: the expansion
        // cannot disagree with `DenyGlob::matches`. A candidate that does
        // not exist on disk is dropped: nothing can open it by name, so
        // denying it adds nothing.
        for candidate in current {
            if std::fs::symlink_metadata(&candidate).is_ok() && g.matches(&candidate) {
                out.push_denied(candidate);
            }
        }
    }
    out.denied.sort();
    out.denied.dedup();
    out.unlistable.sort();
    out.unlistable.dedup();
    check_unlistable(&out.unlistable, roots)?;
    Ok(out)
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

    #[test]
    fn a_plain_file_at_a_wildcard_level_is_not_an_unlistable_directory() {
        let (_d, base) = tmp();
        let home = base.join("h");
        fs::create_dir_all(home.join("proj/sub/docker")).unwrap();
        fs::write(home.join("proj/sub/docker/.env"), "s").unwrap();
        // Plain files sit at the first wildcard level, like ~/.bashrc.
        fs::write(home.join(".bashrc"), "x").unwrap();
        fs::write(home.join(".gitconfig"), "x").unwrap();
        let pattern = format!("{}/*/*/docker/.env", home.display());
        let g = globs(&[pattern.as_str()]);
        let out = expand_anchored(&g, &[home.clone()], &WalkLimits::default()).unwrap();
        assert_eq!(out.denied, vec![home.join("proj/sub/docker/.env")]);
        assert!(
            out.unlistable.is_empty(),
            "plain files are not unlistable directories: {:?}",
            out.unlistable
        );
    }

    #[test]
    fn a_root_that_is_home_or_contains_it_is_not_walked() {
        let (_d, base) = tmp();
        let home = base.join("h");
        let project = home.join("proj");
        let other = base.join("other");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&other).unwrap();
        let kept = without_home_roots_for(
            &home,
            vec![base.clone(), home.clone(), project.clone(), other.clone()],
        );
        assert_eq!(kept.0, vec![project, other]);
        assert_eq!(kept.1, vec![base.clone(), home.clone()]);
    }

    #[test]
    fn the_pre_seal_walk_skips_a_huge_home_and_stays_fast() {
        let (_d, base) = tmp();
        let home = base.join("h");
        let project = home.join("proj");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join(".env"), "s").unwrap();
        // A large home tree: 400 dirs of 200 files, a secret deep inside.
        for d in 0..400 {
            let dir = home.join(format!("big/d{d}"));
            fs::create_dir_all(&dir).unwrap();
            for f in 0..200 {
                fs::write(dir.join(format!("f{f}")), "").unwrap();
            }
        }
        fs::write(home.join("big/d7/.env"), "s").unwrap();
        let g = globs(&["**/.env"]);
        let (roots, _) = without_home_roots_for(&home, vec![home.clone(), project.clone()]);
        let t = Instant::now();
        let out = expand_name_denies(&g, &roots, &WalkLimits::default()).unwrap();
        let took = t.elapsed();
        assert_eq!(out.denied, vec![project.join(".env")]);
        assert!(
            took < std::time::Duration::from_millis(200),
            "walking the kept roots took {took:?}"
        );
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
        assert_eq!(found.denied, vec![r.join("a/b/c/.env"), r.join("x.jwk")]);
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
        assert_eq!(found.denied, vec![r.join("keep/.env")]);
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
        assert_eq!(found.denied, vec![r.join("secret")]);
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
        assert_eq!(found.denied, vec![r.join(".env")]);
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
            WalkError::UnlistableRoot { dir } => {
                panic!("expected a cap hit, got UnlistableRoot {{ dir: {dir:?} }}")
            }
        }
    }

    #[test]
    fn an_unlistable_directory_is_denied_whole_and_does_not_fail_the_walk() {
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
        let res = expand_name_denies(&globs(&["**/.env"]), &[r.clone()], &WalkLimits::default())
            .expect("an unlistable directory must not fail the walk");
        assert_eq!(res.unlistable, vec![path.clone()]);
        assert!(
            !res.denied.contains(&path.join(".env")),
            "nothing inside an unlistable dir can be named; the dir itself is denied: {:?}",
            res.denied
        );
        // The caller denies the directory itself wholesale (fail-closed).
        assert!(
            res.unlistable.iter().any(|u| u == &path),
            "the unlistable directory must be reported so it can be denied whole"
        );
    }

    #[test]
    fn an_unlistable_dir_that_contains_a_walk_root_fails_the_call() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let (_d, r) = tmp();
        // An unlistable WALK ROOT itself: denying it whole would take the
        // grant away (the codebase, the gait dir or a granted tree
        // disappears from the seal and the shell breaks), so instead of
        // narrowing the policy the call fails loudly. 0111 is traversable
        // but not listable.
        let parent = r.join("parent");
        fs::create_dir_all(parent.join("cb")).unwrap();
        fs::write(parent.join("cb/data"), "x").unwrap();
        let root = parent.join("cb");
        let mut perms = fs::metadata(&root).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o111);
        fs::set_permissions(&root, perms.clone()).unwrap();
        struct Restore<'a>(&'a Path, std::fs::Permissions);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                let _ = fs::set_permissions(self.0, self.1.clone());
            }
        }
        let _restore = Restore(&root, {
            let mut p = fs::metadata(&root).unwrap().permissions();
            p.set_mode(0o755);
            p
        });
        let err = expand_name_denies(
            &globs(&["**/.env"]),
            &[root.clone()],
            &WalkLimits::default(),
        )
        .unwrap_err();
        match err {
            WalkError::UnlistableRoot { ref dir } => {
                assert_eq!(dir, &root);
                let msg = err.to_string();
                assert!(msg.contains("parent"), "{msg}");
            }
            other => panic!("expected UnlistableRoot, got {other:?}"),
        }
    }

    #[test]
    fn an_anchored_glob_expands_without_walking_the_tree() {
        let (_d, home) = tmp();
        // 10,000 files beside the prefix: a tree walk over this home would
        // count them; the anchored expansion must stay far below the cap.
        for i in 0..10_000 {
            fs::write(home.join(format!("noise-{i}")), "x").unwrap();
        }
        fs::create_dir_all(home.join(".gait-secret")).unwrap();
        fs::write(home.join(".gait-secret/auth.json"), "x").unwrap();
        // max_entries=99: if the expansion counted more than 100 entries it
        // would hit the cap and fail; instead it must succeed and deny the
        // one matching file.
        let res = expand_anchored(
            &globs(&[format!("{}/.gait-*/auth.json", home.display()).as_str()]),
            &[],
            &WalkLimits {
                max_entries: 99,
                max_millis: 30_000,
            },
        )
        .expect("an anchored glob must not walk the tree");
        assert_eq!(res.denied, vec![home.join(".gait-secret/auth.json")]);
    }

    #[test]
    fn a_trailing_double_star_anchored_glob_denies_the_matched_directory() {
        let (_d, home) = tmp();
        fs::create_dir_all(home.join(".structmux-a/cache")).unwrap();
        fs::write(home.join(".structmux-a/cache/x"), "x").unwrap();
        fs::create_dir_all(home.join(".structmux-b")).unwrap();
        let res = expand_anchored(
            &globs(&[format!("{}/.structmux-*/**", home.display()).as_str()]),
            &[],
            &WalkLimits::default(),
        )
        .unwrap();
        assert_eq!(
            res.denied,
            vec![home.join(".structmux-a"), home.join(".structmux-b")]
        );
    }

    #[test]
    fn a_missing_anchored_prefix_yields_nothing() {
        let (_d, home) = tmp();
        let res = expand_anchored(
            &globs(&[format!("{}/.does-not-exist-*/auth.json", home.display()).as_str()]),
            &[],
            &WalkLimits::default(),
        )
        .unwrap();
        assert_eq!(res, Expansion::default());
    }

    #[test]
    fn an_anchored_glob_confirms_with_the_matcher() {
        let (_d, home) = tmp();
        fs::create_dir_all(home.join(".gait-a")).unwrap();
        fs::write(home.join(".gait-a/other.json"), "x").unwrap();
        let res = expand_anchored(
            &globs(&[format!("{}/.gait-*/auth.json", home.display()).as_str()]),
            &[],
            &WalkLimits::default(),
        )
        .unwrap();
        // `other.json` is expanded as a candidate inside the matched
        // directory but does not match the pattern, so nothing is denied.
        assert_eq!(res.denied, Vec::<PathBuf>::new());
    }

    #[test]
    fn a_literal_anchored_glob_is_denied_when_it_exists() {
        let (_d, home) = tmp();
        fs::create_dir_all(home.join(".ssh")).unwrap();
        let res = expand_anchored(
            &globs(&[format!("{}/.ssh", home.display()).as_str()]),
            &[],
            &WalkLimits::default(),
        )
        .unwrap();
        assert_eq!(res.denied, vec![home.join(".ssh")]);
    }

    #[test]
    fn home_is_not_a_walk_root_unless_the_scope_grants_it() {
        let (_d, home) = tmp();
        fs::write(home.join(".env"), "x").unwrap();
        // The scope's roots are elsewhere; the home directory is NOT a walk
        // root (it was removed from `expand_scope_name_denies_for_seal`), so
        // a `**/.env` under it is not denied by the tree walk. Only anchored
        // `~/...` globs reach into the home, via `expand_anchored`.
        let granted = tmp().1;
        let res =
            expand_name_denies(&globs(&["**/.env"]), &[granted], &WalkLimits::default()).unwrap();
        assert!(
            !res.denied.contains(&home.join(".env")),
            "the home tree must not be walked when it is not a granted root: {:?}",
            res.denied
        );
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
            found.denied,
            vec![r.join(".env"), r.join("keep/.env")],
            "the named symlink is denied; its target's contents are not walked"
        );
    }

    #[test]
    fn a_changed_key_rebuilds_the_cache() {
        let (_d, r) = tmp();
        fs::create_dir_all(r.join("stable")).unwrap();
        fs::write(r.join("stable/.env"), "x").unwrap();
        let cache = r.join("cache.json");
        let stable = vec![r.join("stable")];
        let g = globs(&["**/.env"]);
        let key_a = walk_cache_key(
            &stable,
            &["**/.env".to_string()],
            &[],
            &WalkLimits::default(),
        );
        let key_b = walk_cache_key(
            &stable,
            &["**/.jwk".to_string()],
            &[],
            &WalkLimits::default(),
        );
        let build =
            || expand_name_denies(&g, &stable, &WalkLimits::default()).map(WalkResult::from);
        let (first, outcome_a) = load_or_build(&cache, &key_a, 1, build).unwrap();
        assert!(matches!(outcome_a, CacheOutcome::Built { .. }));
        // The same key is a hit; the file is not rewritten.
        let (second, outcome_b) = load_or_build(&cache, &key_a, 1, build).unwrap();
        assert_eq!(first, second);
        assert!(matches!(outcome_b, CacheOutcome::Hit { .. }));
        // A different key rebuilds and overwrites the file.
        let (_third, outcome_c) = load_or_build(&cache, &key_b, 1, build).unwrap();
        assert!(matches!(outcome_c, CacheOutcome::Built { .. }));
        // The file now serves the new key again.
        let (_fourth, outcome_d) = load_or_build(&cache, &key_b, 1, build).unwrap();
        assert!(matches!(outcome_d, CacheOutcome::Hit { .. }));
    }

    #[test]
    fn a_malformed_cache_file_is_rebuilt_not_trusted() {
        let (_d, r) = tmp();
        fs::create_dir_all(r.join("stable")).unwrap();
        let cache = r.join("cache.json");
        fs::write(&cache, "not json at all {{{").unwrap();
        let stable = vec![r.join("stable")];
        let g = globs(&["**/.env"]);
        let key = walk_cache_key(
            &stable,
            &["**/.env".to_string()],
            &[],
            &WalkLimits::default(),
        );
        let (res, outcome) = load_or_build(&cache, &key, 1, || {
            expand_name_denies(&g, &stable, &WalkLimits::default()).map(WalkResult::from)
        })
        .unwrap();
        assert!(matches!(outcome, CacheOutcome::Built { .. }));
        assert_eq!(res.denied, Vec::<PathBuf>::new());
        // The rewrite fixed the file: the next call is a hit.
        let (_again, outcome2) = load_or_build(&cache, &key, 1, || {
            expand_name_denies(&g, &stable, &WalkLimits::default()).map(WalkResult::from)
        })
        .unwrap();
        assert!(matches!(outcome2, CacheOutcome::Hit { .. }));
    }

    #[test]
    fn a_second_call_reports_a_cache_hit_and_does_not_walk_stable_roots() {
        let (_d, r) = tmp();
        fs::create_dir_all(r.join("stable")).unwrap();
        fs::write(r.join("stable/.env"), "x").unwrap();
        let cache = r.join("cache.json");
        let stable = vec![r.join("stable")];
        let g = globs(&["**/.env"]);
        let key = walk_cache_key(
            &stable,
            &["**/.env".to_string()],
            &[],
            &WalkLimits::default(),
        );
        let (first, first_outcome) = load_or_build(&cache, &key, 1, || {
            expand_name_denies(&g, &stable, &WalkLimits::default()).map(WalkResult::from)
        })
        .unwrap();
        assert!(
            matches!(first_outcome, CacheOutcome::Built { .. }),
            "the first call must build: {first_outcome:?}"
        );
        assert_eq!(first.denied, vec![r.join("stable/.env")]);
        // The second call reports a hit (the note line the hand prints comes
        // from this outcome); the walk itself is not run again.
        let (_second, second_outcome) = load_or_build(&cache, &key, 1, || {
            panic!("the stable walk must not run again on a cache hit");
        })
        .unwrap();
        assert!(
            matches!(second_outcome, CacheOutcome::Hit { .. }),
            "the second call must be a hit: {second_outcome:?}"
        );
    }

    #[test]
    fn a_writable_root_is_never_served_from_the_cache() {
        let (_d, r) = tmp();
        fs::create_dir_all(r.join("w")).unwrap();
        fs::create_dir_all(r.join("ro")).unwrap();
        let (stable, fresh) = stable_roots(&[r.join("w"), r.join("ro")], &[r.join("w")]);
        assert_eq!(stable, vec![r.join("ro")]);
        assert_eq!(fresh, vec![r.join("w")]);
    }

    #[test]
    fn a_root_containing_a_writable_root_is_not_stable() {
        let (_d, r) = tmp();
        // `/var` is not stable when `/var/tmp` is writable; a `~/.config`
        // under a writable `~` is not stable either.
        fs::create_dir_all(r.join("var/tmp")).unwrap();
        fs::create_dir_all(r.join("home/.config")).unwrap();
        fs::create_dir_all(r.join("elsewhere")).unwrap();
        let (stable, fresh) = stable_roots(
            &[r.join("var"), r.join("home/.config"), r.join("elsewhere")],
            &[r.join("var/tmp"), r.join("home")],
        );
        assert_eq!(stable, vec![r.join("elsewhere")]);
        let mut fresh_sorted = fresh.clone();
        fresh_sorted.sort();
        assert_eq!(fresh_sorted, vec![r.join("home/.config"), r.join("var")]);
    }

    #[test]
    fn a_symlink_in_a_stable_root_to_a_writable_tree_is_not_followed() {
        let (_d, r) = tmp();
        fs::create_dir_all(r.join("stable")).unwrap();
        fs::create_dir_all(r.join("w/secret")).unwrap();
        fs::write(r.join("w/secret/.env"), "x").unwrap();
        std::os::unix::fs::symlink(r.join("w"), r.join("stable/link")).unwrap();
        let stable = stable_roots(&[r.join("stable")], &[r.join("w")]).0;
        assert_eq!(stable, vec![r.join("stable")]);
        // The walk of the stable root does not follow the link into the
        // writable tree: nothing under `w` is denied from this walk.
        let g = globs(&["**/.env"]);
        let res = expand_name_denies(&g, &stable, &WalkLimits::default()).unwrap();
        assert!(
            !res.denied.iter().any(|p| p.starts_with(r.join("w"))),
            "the symlink into the writable tree must not be followed: {:?}",
            res.denied
        );
    }

    #[test]
    fn an_expired_cache_entry_is_rebuilt() {
        let (_d, base) = tmp();
        let cache = base.join("c/walk-cache-x.json");
        let build = || Ok(WalkResult::default());
        let (_a, first) = load_or_build_aged(&cache, "k", 1, 600, build).unwrap();
        assert!(matches!(first, CacheOutcome::Built { .. }));
        let (_b, second) = load_or_build_aged(&cache, "k", 1, 600, build).unwrap();
        assert!(matches!(second, CacheOutcome::Hit { .. }));
        // A zero max age expires every entry at once.
        let (_c, third) = load_or_build_aged(&cache, "k", 1, 0, build).unwrap();
        assert!(matches!(third, CacheOutcome::Built { .. }), "{third:?}");
    }

    #[test]
    fn recorded_write_guards_accumulate_and_a_bad_file_is_an_error() {
        let (_d, base) = tmp();
        let dir = base.join("session");
        assert_eq!(read_write_guards(&dir), Ok(vec![]));
        assert!(record_write_guards(&dir, &[PathBuf::from("/srv/a")]));
        assert!(record_write_guards(
            &dir,
            &[PathBuf::from("/srv/a"), PathBuf::from("/srv/b")]
        ));
        assert_eq!(
            read_write_guards(&dir),
            Ok(vec![PathBuf::from("/srv/a"), PathBuf::from("/srv/b")])
        );
        fs::write(dir.join(WALK_GUARDS_FILE), "not json\n").unwrap();
        assert_eq!(read_write_guards(&dir), Err(()));
    }

    #[test]
    fn a_cache_entry_stamped_in_the_future_is_rebuilt() {
        let (_d, base) = tmp();
        let cache = base.join("c/walk-cache-y.json");
        let (_a, first) = load_or_build(&cache, "k", 1, || Ok(WalkResult::default())).unwrap();
        assert!(matches!(first, CacheOutcome::Built { .. }));
        let text = fs::read_to_string(&cache).unwrap();
        let stamped = text.replacen(
            &format!("\"built_unix_secs\":{}", unix_secs()),
            &format!("\"built_unix_secs\":{}", unix_secs() + 100_000),
            1,
        );
        assert_ne!(text, stamped, "the stamp must be in the file");
        fs::write(&cache, stamped).unwrap();
        let (_b, second) = load_or_build(&cache, "k", 1, || Ok(WalkResult::default())).unwrap();
        assert!(matches!(second, CacheOutcome::Built { .. }), "{second:?}");
    }

    #[test]
    fn a_root_that_cannot_be_resolved_is_walked_fresh() {
        // A root that does not exist cannot be canonicalised: caching it
        // would store an empty walk and hide everything that appears inside
        // it later, so it must come back fresh, never stable.
        let (_d, r) = tmp();
        let (stable, fresh) = stable_roots(&[r.join("does-not-exist")], &[]);
        assert!(
            stable.is_empty(),
            "an unresolvable root must not be stable: {stable:?}"
        );
        assert_eq!(fresh, vec![r.join("does-not-exist")]);
    }

    #[test]
    fn read_and_write_patterns_do_not_collide_in_the_key() {
        let roots = vec![PathBuf::from("/x")];
        let a = walk_cache_key(
            &roots,
            &["**/a".to_string()],
            &["**/b".to_string()],
            &WalkLimits::default(),
        );
        let b = walk_cache_key(
            &roots,
            &["**/b".to_string()],
            &["**/a".to_string()],
            &WalkLimits::default(),
        );
        assert_ne!(
            a, b,
            "read=[A]/write=[B] and read=[B]/write=[A] must not collide"
        );
    }

    #[test]
    fn stable_roots_never_include_a_guard_path_or_its_ancestors_or_descendants() {
        let (_d, r) = tmp();
        fs::create_dir_all(r.join("guard/sub")).unwrap();
        fs::create_dir_all(r.join("guard/sub/inside")).unwrap();
        // The guard itself exists here; an ANCESTOR of the guard is `r/guard`.
        fs::create_dir_all(r.join("elsewhere")).unwrap();
        let guard = r.join("guard/sub");
        let (stable, fresh) = stable_roots(
            &[
                guard.clone(),
                r.join("guard/sub/inside"),
                r.join("guard"),
                r.join("elsewhere"),
            ],
            &[guard],
        );
        assert_eq!(
            stable,
            vec![r.join("elsewhere")],
            "only a root unrelated to every guard is stable: {stable:?}"
        );
        let mut fresh_sorted = fresh.clone();
        fresh_sorted.sort();
        assert_eq!(
            fresh_sorted,
            vec![
                r.join("guard"),
                r.join("guard/sub"),
                r.join("guard/sub/inside"),
            ],
            "a guard path, something inside it and something containing it are all fresh"
        );
    }
}

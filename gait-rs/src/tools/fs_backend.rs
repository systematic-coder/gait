//! Swappable filesystem backend for the read/write/edit tools.
//!
//! `FsBackend` is the seam behind the read/write/edit tools. Two impls:
//! [`LocalFs`] (direct `std::fs`, the default) and [`BufferedFs`] (an in-memory
//! buffer the spine supplies for delegated ops — reads serve it, writes are
//! captured into `final_content` instead of touching disk).
//!
//! Method set is intentionally minimal and driven by what the five tool files
//! (`read.rs`, `write.rs`, `edit/replace.rs`, `edit/append.rs`,
//! `edit/prepend.rs`) actually call today. No speculative methods (no
//! `read_dir`, no `metadata`).
//!
//! Today every tool talks to `std::fs` directly. That keeps the code simple,
//! but it means a future delegation target (e.g. an ACP client exposing the
//! editor's unsaved-buffer state via `fs/read_text_file`/`fs/write_text_file`)
//! would have to rewrite five tool bodies to plug in.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The set of filesystem operations the read/write/edit tools need.
///
/// All methods take `&Path` (matching `std::fs` ergonomics) and return
/// [`std::io::Result`] so callers can use `?` / `.map_err(...)` the same way
/// they did against `std::fs`.
pub trait FsBackend: Send + Sync {
    /// Read the entire file as UTF-8 text. On a missing file or non-UTF-8
    /// bytes the underlying `std::io::Error` is returned — identical to
    /// [`std::fs::read_to_string`].
    fn read_to_string(&self, path: &Path) -> std::io::Result<String>;

    /// Read up to `len` bytes from the start of the file. Used by the
    /// binary-sniff heuristic in `read.rs`; we don't want to slurp a 4 GB
    /// file just to decide it's binary.
    ///
    /// Returns the number of bytes actually read (0..=len); a short read is
    /// not an error and is the expected case for files smaller than `len`.
    fn read_bytes_prefix(&self, path: &Path, len: usize) -> std::io::Result<Vec<u8>>;

    /// Write `contents` to `path`, creating or truncating as needed. Mirrors
    /// [`std::fs::write`].
    fn write(&self, path: &Path, contents: &[u8]) -> std::io::Result<()>;

    /// Create `path` and any missing parents. Mirrors
    /// [`std::fs::create_dir_all`].
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()>;

    /// Whether `path` currently exists on the filesystem. Mirrors
    /// [`std::path::Path::exists`].
    fn exists(&self, path: &Path) -> bool;

    /// Delegated writes only: the bytes the tool wrote, drained on read.
    /// `LocalFs` (real disk) never captures — this defaults to `None`.
    fn captured_write(&self) -> Option<Vec<u8>> {
        None
    }
}

/// Default `FsBackend` — a direct pass-through to `std::fs::*`. Byte-for-byte
/// identical behavior to the pre-seam tools.
#[derive(Debug, Default, Clone, Copy)]
pub struct LocalFs;

impl FsBackend for LocalFs {
    fn read_to_string(&self, path: &Path) -> std::io::Result<String> {
        std::fs::read_to_string(path)
    }

    fn read_bytes_prefix(&self, path: &Path, len: usize) -> std::io::Result<Vec<u8>> {
        let mut file = std::fs::File::open(path)?;
        // Cap the read at `len` so we don't pull arbitrary file sizes into
        // memory for the binary-sniff heuristic.
        let mut buf = vec![0u8; len];
        let mut filled = 0usize;
        while filled < len {
            match file.read(&mut buf[filled..])? {
                0 => break,
                n => filled += n,
            }
        }
        buf.truncate(filled);
        Ok(buf)
    }

    /// Writes by rename, so a reader that already opened the file (libgit2
    /// memory-maps checkpointed files) keeps the old bytes instead of seeing
    /// the file emptied under it. See [`write_by_rename`] for the steps.
    fn write(&self, path: &Path, contents: &[u8]) -> std::io::Result<()> {
        write_by_rename(path, contents)
    }

    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(path)
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }
}

/// Longest symlink chain `write` follows before giving up, as the OS does.
const MAX_LINK_HOPS: usize = 40;

/// Prefix of the temp files `write_by_rename` creates next to a target. The
/// checkpoint excludes `.gait-write-*` so these never enter a snapshot.
const WRITE_TEMP_PREFIX: &str = ".gait-write-";

/// Replace the file at `path` with `contents` without truncating it in place.
///
/// Symlinks are followed so the link itself survives. Anything that exists and
/// is not a regular file is written directly. For a regular file the bytes go
/// to a `.gait-write-<uuid>` temp file in the same folder, which is then renamed
/// over the target, keeping the target's permissions. If the folder refuses
/// new files the write goes in place instead.
fn write_by_rename(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;

    let target = resolve_write_target(path)?;
    let existing = match std::fs::metadata(&target) {
        Ok(meta) if !meta.is_file() => return std::fs::write(&target, contents),
        Ok(meta) => Some(meta.permissions()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };

    // A rename ignores the file's own write bit, so check it first.
    if existing.is_some() {
        OpenOptions::new().write(true).open(&target)?;
    }

    let folder = target.parent().unwrap_or_else(|| Path::new("."));
    let temp = folder.join(format!("{WRITE_TEMP_PREFIX}{}", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    if existing.is_some() {
        // The target's content must not be readable by others while it is staged.
        options.mode(0o600);
    }
    let file = match options.open(&temp) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return std::fs::write(&target, contents);
        }
        Err(error) => return Err(error),
    };

    if let Err(first) = stage_and_rename(file, &temp, &target, contents, existing) {
        return Err(match std::fs::remove_file(&temp) {
            Ok(()) => first,
            Err(_) => std::io::Error::new(first.kind(), TempCleanupError { temp, first }),
        });
    }
    Ok(())
}

/// A write failed and its temp file could not be removed either. Keeps the
/// write's own error as the source and names the leftover temp file.
#[derive(Debug)]
struct TempCleanupError {
    temp: PathBuf,
    first: std::io::Error,
}

impl std::fmt::Display for TempCleanupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "could not remove temp file {}", self.temp.display())
    }
}

impl std::error::Error for TempCleanupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.first)
    }
}

/// Fill the staged temp file, give it the target's permissions, and rename it
/// over the target.
fn stage_and_rename(
    mut file: std::fs::File,
    temp: &Path,
    target: &Path,
    contents: &[u8],
    permissions: Option<std::fs::Permissions>,
) -> std::io::Result<()> {
    use std::io::Write;
    file.write_all(contents)?;
    if let Some(permissions) = permissions {
        file.set_permissions(permissions)?;
    }
    drop(file);
    std::fs::rename(temp, target)
}

/// Follow `path` through any symlinks and return the final path, which may not
/// exist yet (a dangling link names the file to create). Relative link targets
/// are resolved against the link's folder. Gives up with `ELOOP` after
/// [`MAX_LINK_HOPS`] hops.
fn resolve_write_target(path: &Path) -> std::io::Result<PathBuf> {
    let mut current = path.to_path_buf();
    let mut hops = 0;
    loop {
        let meta = match std::fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(current),
            Err(error) => return Err(error),
        };
        if !meta.file_type().is_symlink() {
            return Ok(current);
        }
        if hops == MAX_LINK_HOPS {
            return Err(std::io::Error::from_raw_os_error(libc::ELOOP));
        }
        hops += 1;
        let link = std::fs::read_link(&current)?;
        let folder = current.parent().unwrap_or_else(|| Path::new(""));
        current = folder.join(link);
    }
}

/// In-memory backend for a delegated fs op. Serves the spine-supplied buffer for
/// reads and captures the tool's write instead of hitting disk. Exactly one file
/// is in play per hand call, so it ignores the path argument and serves its one blob.
pub struct BufferedFs {
    #[allow(dead_code)] // kept for debugging/trace; content is the source of truth
    path: PathBuf,
    content: Option<Vec<u8>>,
    captured: Mutex<Option<Vec<u8>>>,
}

impl BufferedFs {
    pub fn new(path: PathBuf, content: Option<Vec<u8>>) -> Self {
        Self {
            path,
            content,
            captured: Mutex::new(None),
        }
    }
}

impl FsBackend for BufferedFs {
    fn read_to_string(&self, _path: &Path) -> std::io::Result<String> {
        match &self.content {
            Some(b) => String::from_utf8(b.clone()).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "non-utf8 buffer")
            }),
            None => Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no prefetched buffer",
            )),
        }
    }
    fn read_bytes_prefix(&self, _path: &Path, len: usize) -> std::io::Result<Vec<u8>> {
        match &self.content {
            Some(b) => Ok(b.iter().take(len).copied().collect()),
            None => Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no prefetched buffer",
            )),
        }
    }
    fn write(&self, _path: &Path, contents: &[u8]) -> std::io::Result<()> {
        *self.captured.lock().unwrap() = Some(contents.to_vec());
        Ok(())
    }
    fn create_dir_all(&self, _path: &Path) -> std::io::Result<()> {
        Ok(()) // no-op: the editor creates the file on write_text_file
    }
    fn exists(&self, _path: &Path) -> bool {
        self.content.is_some()
    }
    fn captured_write(&self) -> Option<Vec<u8>> {
        self.captured.lock().unwrap().take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn local_fs_round_trips_read_write_exists() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("hello.txt");
        let fs = LocalFs;

        // exists() is false before write
        assert!(!fs.exists(&path));

        // write -> exists -> read back identical bytes
        let payload = b"hello\nworld\n";
        fs.write(&path, payload).unwrap();
        assert!(fs.exists(&path));
        let got = fs.read_to_string(&path).unwrap();
        assert_eq!(got, "hello\nworld\n");
        assert_eq!(got.as_bytes(), payload);
    }

    #[test]
    fn read_bytes_prefix_returns_short_read_for_small_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("tiny.bin");
        let fs = LocalFs;
        fs.write(&path, b"abc").unwrap();

        // Asking for more than the file holds returns exactly what was there.
        let prefix = fs.read_bytes_prefix(&path, 4096).unwrap();
        assert_eq!(prefix, b"abc");
    }

    #[test]
    fn create_dir_all_makes_nested_path() {
        let dir = TempDir::new().unwrap();
        let nested = dir.path().join("a").join("b").join("c");
        let fs = LocalFs;
        assert!(!fs.exists(&nested));
        fs.create_dir_all(&nested).unwrap();
        assert!(fs.exists(&nested));
    }

    #[test]
    fn read_to_string_errors_on_missing_file() {
        let dir = TempDir::new().unwrap();
        let fs = LocalFs;
        let err = fs.read_to_string(&dir.path().join("nope.txt")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn buffered_fs_serves_prefetch_and_captures_writes() {
        use std::path::Path;
        let fs = BufferedFs::new(Path::new("/ws/a.rs").to_path_buf(), Some(b"hello".to_vec()));
        assert_eq!(fs.read_to_string(Path::new("/ws/a.rs")).unwrap(), "hello");
        assert_eq!(
            fs.read_bytes_prefix(Path::new("/ws/a.rs"), 3).unwrap(),
            b"hel"
        );
        assert!(fs.exists(Path::new("/ws/a.rs")));
        assert!(fs.captured_write().is_none());

        fs.write(Path::new("/ws/a.rs"), b"NEW").unwrap();
        assert_eq!(fs.captured_write().as_deref(), Some(&b"NEW"[..]));
        assert!(fs.captured_write().is_none(), "captured_write drains once");
    }

    #[test]
    fn buffered_fs_new_file_reports_absent() {
        use std::path::Path;
        let fs = BufferedFs::new(Path::new("/ws/new.rs").to_path_buf(), None);
        assert!(!fs.exists(Path::new("/ws/new.rs")));
        assert!(fs.read_to_string(Path::new("/ws/new.rs")).is_err());
    }

    #[test]
    fn local_fs_captured_write_is_none() {
        assert!(LocalFs.captured_write().is_none());
    }

    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_reader_that_opened_the_file_before_a_write_still_reads_the_old_bytes() {
        use std::io::Read;
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, "old").unwrap();
        let mut open = std::fs::File::open(&path).unwrap();

        LocalFs.write(&path, b"new").unwrap();

        let mut old = String::new();
        open.read_to_string(&mut old).unwrap();
        assert_eq!(old, "old", "the open handle must keep the old bytes");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        let names: Vec<std::ffi::OsString> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("f.txt")]);
    }

    #[test]
    fn write_keeps_mode_and_follows_a_symlink() {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("target.txt");
        std::fs::write(&target, "old").unwrap();
        set_mode(&target, 0o750);
        let link = dir.path().join("link.txt");
        symlink("target.txt", &link).unwrap();

        LocalFs.write(&link, b"new").unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link must stay a link"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
        assert_eq!(mode_of(&target), 0o750);

        // A link whose target does not exist yet: the target is created.
        let dangling = dir.path().join("dangling.txt");
        symlink("created.txt", &dangling).unwrap();
        LocalFs.write(&dangling, b"hi").unwrap();
        assert!(std::fs::symlink_metadata(&dangling)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("created.txt")).unwrap(),
            "hi"
        );
    }

    #[test]
    fn write_goes_in_place_when_the_folder_refuses_new_files() {
        let dir = TempDir::new().unwrap();
        let folder = dir.path().join("locked");
        std::fs::create_dir(&folder).unwrap();
        let file = folder.join("f.txt");
        std::fs::write(&file, "old").unwrap();
        set_mode(&file, 0o644);
        set_mode(&folder, 0o555);

        let result = LocalFs.write(&file, b"new");

        // Restore the folder before the temp dir drops, even when the write failed.
        set_mode(&folder, 0o755);
        result.unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
    }

    #[test]
    fn write_refuses_a_read_only_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("ro.txt");
        std::fs::write(&path, "old").unwrap();
        set_mode(&path, 0o444);

        let result = LocalFs.write(&path, b"new");

        // Restore so the temp dir can clean up, even when the assertions fail.
        set_mode(&path, 0o644);
        assert!(result.is_err(), "a read-only file must refuse the write");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
        let names: Vec<std::ffi::OsString> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("ro.txt")]);
    }
}

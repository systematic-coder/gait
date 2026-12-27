//! Reading the tail of a shell command's spool file.

use std::path::Path;

/// The LAST `16 KiB` of a spool file, as a string. A failed read yields an
/// empty tail — no claim — and the error is dropped, never stringified into
/// the model text. Lossy UTF-8: denial lines are prose, not binary payloads.
pub(crate) fn read_spool_tail(spool: &Path) -> String {
    const TAIL_BYTES: u64 = 16 * 1024;
    // Only a regular file is read: opening a FIFO (a spool path swapped for
    // one) blocks until a writer appears, which would hang the hand.
    match std::fs::metadata(spool) {
        Ok(meta) if meta.is_file() => {}
        _ => return String::new(),
    }
    let Ok(file) = std::fs::File::open(spool) else {
        return String::new();
    };
    let len = match file.metadata() {
        Ok(meta) => meta.len(),
        Err(_) => return String::new(),
    };
    let start = len.saturating_sub(TAIL_BYTES);
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut file = file;
    if file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buf = Vec::new();
    // A short read at EOF is fine; any other read failure also just means
    // the tail is unavailable and no claim is made.
    if file.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&buf).into_owned()
}

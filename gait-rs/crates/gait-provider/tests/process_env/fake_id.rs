//! The one `fake-<n>` id counter for the fake user providers these tests
//! install: the installed provider table is one per process.

/// The next unused `fake-<n>` provider id.
pub(super) fn next_fake_id() -> usize {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

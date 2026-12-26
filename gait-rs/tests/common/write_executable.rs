/// Writes `script` to `path` as an executable through a child shell, so this process never holds
/// the file open for writing: a fork in another thread would inherit that handle, and running the
/// script would then fail with "text file busy".
pub fn write_executable(path: &std::path::Path, script: &str) {
    let status = std::process::Command::new("sh")
        .args([
            "-c",
            "printf '%s' \"$1\" > \"$2\" && chmod 755 \"$2\"",
            "sh",
            script,
        ])
        .arg(path)
        .status()
        .expect("run sh");
    assert!(
        status.success(),
        "writing {} failed: {status}",
        path.display()
    );
}

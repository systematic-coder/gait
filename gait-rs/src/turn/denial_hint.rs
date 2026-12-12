//! Naming the rule behind a sandbox denial.
//!
//! When a sealed `shell` command fails with EACCES/EPERM, the hand scans the
//! command output for absolute paths tied to a denial line and classifies each
//! path against the scope it was sealed with: a configured deny pattern, the
//! granted roots, or an explicit grant. The first claimable path becomes a
//! `SandboxDenied` record whose hint names the exact rule, so the model can
//! stop retrying and ask the user instead of guessing.
//!
//! Every denial the model sees uses the gait coded-error shape: the hint text
//! starts with `error[gait.sandbox.<code>]: ` (see [`SandboxDenial`]).

use std::path::{Path, PathBuf};

use gait_sandbox::sandbox::{DenyPolicy, SandboxScope};

/// POSIX error strings that indicate a filesystem permission denial (EACCES /
/// EPERM) in a shell command's combined output.
pub(crate) const FILESYSTEM_DENIAL_SIGNATURES: &[&str] =
    &["Permission denied", "Operation not permitted"];

/// Network-denial signatures, gated on the scope's network policy being Deny
/// so a real network outage isn't misattributed to the sandbox.
pub(crate) const NETWORK_DENIAL_SIGNATURES: &[&str] = &[
    "Failed host lookup",
    "SocketException",
    "CERTIFICATE_VERIFY_FAILED",
    "Connection refused",
];

/// The coded denials the sandbox layer can surface to the model. The enum
/// itself carries no data — each variant exists so its code has exactly one
/// registered spelling; callers render hints with [`SandboxDenial::prefix`].
#[derive(Debug, thiserror::Error, coded_error::CodedError)]
#[allow(clippy::enum_variant_names)]
#[coded(namespace = "gait.sandbox")]
pub(crate) enum SandboxDenial {
    #[error("sandbox denied a path read")]
    #[coded(code = "denied_path_read", class = Logical)]
    DeniedPathRead,
    #[error("sandbox denied a path write")]
    #[coded(code = "denied_path_write", class = Logical)]
    DeniedPathWrite,
    /// A `shell` command that tried to bind/listen on a local port while the
    /// scope had `local_bind` false.
    #[error("sandbox denied a local bind")]
    #[coded(code = "denied_bind", class = Logical)]
    DeniedBind,
    #[error("sandbox denied network access")]
    #[coded(code = "denied_network", class = Logical)]
    DeniedNetwork,
}

impl SandboxDenial {
    /// The `error[gait.sandbox.<code>]: ` prefix every hint of this denial
    /// starts with.
    pub(crate) fn prefix(&self) -> String {
        format!("error[{}]: ", coded_error::CodedError::code(self))
    }
}

/// Absolute paths tied to a `Permission denied` / `Operation not permitted`
/// line in `output` (`'/p'`, `/p:`, `open /p`), deduplicated, in order, at
/// most 5. A path is kept only when the agent plausibly typed it: it must be
/// a substring of the command, or equal/descend from the shell's cwd (so
/// `ls -R` listings of paths the agent never wrote are not claimed). Relative
/// paths in the output are ignored.
pub(crate) fn denied_paths_in_output(output: &str, cmd: &str, cwd: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    for line in output.lines() {
        if !FILESYSTEM_DENIAL_SIGNATURES
            .iter()
            .any(|sig| line.contains(sig))
        {
            continue;
        }
        for token in absolute_path_tokens(line) {
            let path = PathBuf::from(&token);
            if !path.is_absolute() {
                continue;
            }
            let typed = cmd.contains(&token) || path == cwd || path.starts_with(cwd);
            if !typed || paths.contains(&path) {
                continue;
            }
            paths.push(path);
            if paths.len() == 5 {
                return paths;
            }
        }
    }
    paths
}

/// The absolute-path-shaped tokens in one output line: runs of
/// non-whitespace starting at a `/` that begins a path (preceded by
/// whitespace, a quote, `=`, `(`, or the line start), with the shell's
/// trailing punctuation (`:`, `,`, quotes, `)`) stripped.
fn absolute_path_tokens(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'/'
            && (i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b'\'' | b'"' | b'=' | b'('))
        {
            let start = i;
            let mut end = i;
            while end < bytes.len() && !bytes[end].is_ascii_whitespace() {
                end += 1;
            }
            let token = line[start..end]
                .trim_end_matches([':', ',', ')', '\'', '"'])
                .trim_start_matches(['\'', '"'])
                .to_string();
            if token.len() > 1 && token.contains('/') {
                tokens.push(token);
            }
            i = end;
        } else {
            i += 1;
        }
    }
    tokens
}

/// The denial dimension for one matched output line: `write` when the line or
/// command shows a creating/removing/writing operation (or a `>` redirect in
/// the command), `read` when it shows an open/read/access/ls failure,
/// otherwise `write` (the previous unconditional default).
pub(crate) fn denial_dimension(line: &str, cmd: &str) -> &'static str {
    let write_markers = [
        "cannot create",
        "cannot remove",
        "cannot write",
        "cannot mkdir",
        "cannot rename",
        "cannot touch",
    ];
    let lower_line = line.to_lowercase();
    let lower_cmd = cmd.to_lowercase();
    if write_markers
        .iter()
        .any(|m| lower_line.contains(m) || lower_cmd.contains(m))
        || lower_cmd.contains('>')
    {
        return "write";
    }
    let read_markers = ["cannot open", "cannot read", "cannot access"];
    if read_markers
        .iter()
        .any(|m| lower_line.contains(m) || lower_cmd.contains(m))
        || is_ls_invocation(&lower_line)
        || is_ls_invocation(&lower_cmd)
        || runs_read_verb(&lower_cmd)
    {
        return "read";
    }
    "write"
}

/// The first output line that carries a filesystem denial signature — the
/// line [`denial_dimension`] classifies. Empty string when no line matches,
/// which falls through to the write default.
pub(crate) fn first_denied_line(output: &str) -> &str {
    output
        .lines()
        .find(|line| {
            FILESYSTEM_DENIAL_SIGNATURES
                .iter()
                .any(|sig| line.contains(sig))
        })
        .unwrap_or("")
}

/// [`first_denied_line`] + [`denial_dimension`] in one step, as the hand uses it.
pub(crate) fn first_denied_line_dimension(output: &str, cmd: &str) -> &'static str {
    denial_dimension(first_denied_line(output), cmd)
}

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

/// The text the denial scan reads for one shell result.
///
/// In production the shell tool spools its stdout/stderr to the file named by
/// `config.output_spool`, so `result_json["output"]` carries only the
/// `[exit N] [cwd: ..]` line. When a spool is configured AND the call exited
/// non-zero, the scan reads the LAST 16 KiB of that file; otherwise it reads
/// `result_json["output"]`. A failed spool read yields no text at all, so no
/// claim is made and the read error never reaches the model text.
pub(crate) fn denial_scan_text(result_json: &serde_json::Value, spool: Option<&Path>) -> String {
    let failed = result_json
        .get("exit_code")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0)
        != 0;
    match spool.filter(|_| failed) {
        Some(spool) => read_spool_tail(spool),
        None => result_json
            .get("output")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string(),
    }
}

/// Commands whose only job is to read their file arguments. A bare
/// `cat: ...: Permission denied` names no operation, so the verb is the
/// evidence that the denied access was a read.
const READ_VERBS: &[&str] = &[
    "cat", "head", "tail", "less", "more", "grep", "rg", "stat", "wc", "diff",
];

/// Whether some pipeline or `&&`/`;` segment of `cmd` starts with a read verb
/// (`cd x && cat f`, `cat f | wc -l`). `cmd` is lowercased by the caller.
fn runs_read_verb(cmd: &str) -> bool {
    cmd.split(['|', ';', '&']).any(|segment| {
        segment
            .split_whitespace()
            .next()
            .is_some_and(|word| READ_VERBS.contains(&word))
    })
}

/// A standalone `ls` invocation (`ls`, `ls:`, `ls `, preceded by whitespace
/// or the string start) — not `ls` embedded in another word.
fn is_ls_invocation(text: &str) -> bool {
    let mut rest = text;
    while let Some(idx) = rest.find("ls") {
        let before_ok = idx == 0
            || rest[..idx]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_whitespace() || c == ':');
        let after = &rest[idx + 2..];
        let after_ok = after.is_empty()
            || after.starts_with(' ')
            || after.starts_with(':')
            || after.starts_with('\'');
        if before_ok && after_ok {
            return true;
        }
        rest = after;
    }
    false
}

/// Classify candidate denial paths against the scope the call was sealed
/// with. The first path that is inside a read_deny/write_deny wins with the
/// matched pattern; otherwise the first path outside the granted roots wins
/// with `outside the granted roots`. A path is GRANTED — and never claimed —
/// when it is under a `readable` root (for reads), a `writable` root (for
/// reads and writes), `scope.read_all` is set, or it is a platform system
/// read path. Returns the claimed path and the rule that explains the denial.
pub(crate) fn classify_shell_denial(
    paths: &[PathBuf],
    scope: &SandboxScope,
    dimension: &str,
) -> Option<(PathBuf, String)> {
    for path in paths {
        let deny: &DenyPolicy = if dimension == "read" {
            &scope.read_deny
        } else {
            &scope.write_deny
        };
        let allow_in_deny: &[std::path::PathBuf] = if dimension == "read" {
            &[]
        } else {
            &scope.write_allow_in_deny
        };
        if let Some(pattern) = super::hand::classify_denial_by_path(path, deny, allow_in_deny) {
            return Some((path.clone(), pattern));
        }
        if path_is_granted(path, scope, dimension) {
            continue;
        }
        return Some((path.clone(), "outside the granted roots".to_string()));
    }
    None
}

/// Whether the sandbox explicitly grants this path, so a `Permission denied`
/// seen for it must NOT be attributed to the sandbox.
pub(crate) fn path_is_granted(path: &Path, scope: &SandboxScope, dimension: &str) -> bool {
    if scope.read_all && dimension == "read" {
        return true;
    }
    // One shared cleaned path (so `..` cannot step out of a granted root).
    let path = gait_sandbox::sandbox::clean_target(Path::new("/"), path);
    let under_any = |roots: &[PathBuf]| roots.iter().any(|r| path.starts_with(r));
    match dimension {
        "read" => {
            under_any(&scope.readable)
                || under_any(&scope.writable)
                || gait_sandbox::sandbox::platform_system_reads()
                    .iter()
                    .any(|r| path.starts_with(r))
        }
        _ => under_any(&scope.writable),
    }
}

/// The one-sentence model hint for a claimed path denial: it names the path,
/// the dimension and the rule, starts with the coded prefix and ends with the
/// fixed do-not-retry tail.
pub(crate) fn path_denial_hint(path: &Path, dimension: &str, rule: &str) -> String {
    let denial = if dimension == "read" {
        SandboxDenial::DeniedPathRead
    } else {
        SandboxDenial::DeniedPathWrite
    };
    format!(
        "{}The sandbox denied {dimension} access to {} ({rule}). Only the user can change the sandbox config. Do not retry it; tell the user which rule blocked this call and ask.",
        denial.prefix(),
        path.display(),
    )
}

/// Bind-denial signatures: a line is a bind refusal when it carries a
/// `Permission denied` / `Operation not permitted` signature AND the whole
/// word `bind` or `listen` (or the Python socket form `server_bind`). A
/// line that merely contains `Address` alone is NOT a bind refusal.
pub(crate) const BIND_DENIAL_SIGNATURES: &[&str] =
    &["Permission denied", "Operation not permitted"];

/// Whether `word` is a whole word in `text`. Word separators are whitespace
/// and shell punctuation only — NOT `/` or `.`, so `listen` inside a path
/// (`/var/listen/config`) is not a whole word.
fn has_word(text: &str, word: &str) -> bool {
    text.split(|c: char| c.is_whitespace() || matches!(c, ':' | ',' | '\'' | '"' | '(' | ')'))
        .any(|t| t == word)
}

/// Whether the command itself binds or listens (`bind`/`listen` as a word, or
/// the Python method call `.bind(` / `.listen(`). Python's socket error line
/// (`Permission denied`) names neither, so the command is the evidence there.
fn command_binds(cmd: &str) -> bool {
    has_word(cmd, "bind")
        || has_word(cmd, "listen")
        || cmd.contains(".bind(")
        || cmd.contains(".listen(")
}

/// Whether one output line is a bind/listen refusal, for a command `cmd`.
fn line_is_bind_denial(line: &str, cmd: &str) -> bool {
    BIND_DENIAL_SIGNATURES.iter().any(|sig| line.contains(sig))
        && (has_word(line, "bind")
            || has_word(line, "listen")
            || line.contains("server_bind")
            || command_binds(cmd))
}

/// The first output line that is a bind refusal, when the call's scope has
/// `local_bind` false — the sandbox is then the only plausible explanation
/// for the port refusal. `None` otherwise.
pub(crate) fn bind_denial_claim<'a>(
    output: &'a str,
    cmd: &str,
    local_bind: bool,
) -> Option<&'a str> {
    if local_bind {
        return None;
    }
    output.lines().find(|line| line_is_bind_denial(line, cmd))
}

/// The one-sentence model hint for a bind refusal: it names the exact switch
/// that would allow the bind and the fixed do-not-retry tail.
pub(crate) fn bind_denial_hint() -> String {
    format!(
        "{}sandbox denied binding a local port for this command; the switch is \
         sandbox.tools.shell.local_bind. Only the user can change the sandbox \
         config. Do not retry it; tell the user and ask.",
        SandboxDenial::DeniedBind.prefix()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use gait_sandbox::sandbox::DenyPolicy;

    fn scope_with(
        readable: &[&str],
        writable: &[&str],
        read_all: bool,
        read_deny: DenyPolicy,
        write_deny: DenyPolicy,
    ) -> SandboxScope {
        SandboxScope {
            readable: readable.iter().map(PathBuf::from).collect(),
            writable: writable.iter().map(PathBuf::from).collect(),
            read_all,
            read_deny,
            write_deny,
            ..SandboxScope::default()
        }
    }

    #[test]
    fn sandbox_denial_codes_are_unique_and_registered() {
        use coded_error::CodedError;
        let codes: Vec<&str> = [
            SandboxDenial::DeniedPathRead,
            SandboxDenial::DeniedPathWrite,
            SandboxDenial::DeniedBind,
            SandboxDenial::DeniedNetwork,
        ]
        .iter()
        .map(CodedError::code)
        .collect();
        coded_error::check_codes("gait.sandbox.", &[codes.as_slice()]).unwrap();
        assert_eq!(
            codes,
            [
                "gait.sandbox.denied_path_read",
                "gait.sandbox.denied_path_write",
                "gait.sandbox.denied_bind",
                "gait.sandbox.denied_network"
            ]
        );
    }

    #[test]
    fn a_path_hint_starts_with_its_coded_prefix() {
        let read = path_denial_hint(Path::new("/ws/.env"), "read", "**/.env");
        assert!(
            read.starts_with("error[gait.sandbox.denied_path_read]: "),
            "{read}"
        );
        assert!(read.contains("/ws/.env"));
        assert!(read.contains("**/.env"));
        let write = path_denial_hint(
            Path::new("/ws/out.txt"),
            "write",
            "outside the granted roots",
        );
        assert!(
            write.starts_with("error[gait.sandbox.denied_path_write]: "),
            "{write}"
        );
        assert!(write.ends_with(
            "Only the user can change the sandbox config. Do not retry it; tell the user which rule blocked this call and ask."
        ));
    }

    #[test]
    fn denied_paths_are_extracted_from_cat_and_ls_errors() {
        let cmd = "cat /ws/.env && ls /ws/secret";
        let output = concat!(
            "cat: /ws/.env: Permission denied\n",
            "ls: cannot open '/ws/secret': Permission denied\n",
        );
        let paths = denied_paths_in_output(output, cmd, Path::new("/ws"));
        assert_eq!(
            paths,
            vec![PathBuf::from("/ws/.env"), PathBuf::from("/ws/secret")]
        );
    }

    #[test]
    fn a_path_the_agent_never_typed_is_not_claimed() {
        // `ls -R` output names paths the agent never typed and that are not
        // under the cwd: they must not be claimed.
        let cmd = "ls -R /elsewhere";
        let output = "ls: cannot open '/somewhere/else/data': Permission denied\n";
        assert!(denied_paths_in_output(output, cmd, Path::new("/ws")).is_empty());
    }

    #[test]
    fn a_path_in_a_name_deny_is_named_with_its_pattern() {
        let scope = scope_with(
            &["/ws"],
            &["/ws"],
            false,
            DenyPolicy {
                subpaths: vec![],
                globs: vec!["**/.env".to_string()],
            },
            DenyPolicy::default(),
        );
        let (path, rule) = classify_shell_denial(&[PathBuf::from("/ws/.env")], &scope, "read")
            .expect("a denied path must be claimed");
        assert_eq!(path, PathBuf::from("/ws/.env"));
        assert_eq!(rule, "**/.env");
    }

    #[test]
    fn a_path_outside_the_granted_roots_is_named_as_such() {
        let scope = scope_with(
            &["/ws"],
            &["/ws"],
            false,
            DenyPolicy::default(),
            DenyPolicy::default(),
        );
        let (path, rule) = classify_shell_denial(&[PathBuf::from("/elsewhere/x")], &scope, "read")
            .expect("an out-of-roots path must be claimed");
        assert_eq!(path, PathBuf::from("/elsewhere/x"));
        assert_eq!(rule, "outside the granted roots");
    }

    #[test]
    fn a_granted_path_is_not_claimed() {
        let scope = scope_with(
            &["/ws/read"],
            &["/ws/write"],
            false,
            DenyPolicy::default(),
            DenyPolicy::default(),
        );
        // /usr/bin/x: a platform system read (read_all false).
        // /ws/write/out.txt: under a writable root, granted for read AND write.
        // /ws/read/in.txt: under a readable root, granted for read.
        let paths = [
            PathBuf::from("/usr/bin/x"),
            PathBuf::from("/ws/write/out.txt"),
            PathBuf::from("/ws/read/in.txt"),
        ];
        assert!(classify_shell_denial(&paths, &scope, "read").is_none());
        // For write only writable roots (and their descendants) are granted.
        assert!(
            classify_shell_denial(&[PathBuf::from("/ws/write/out.txt")], &scope, "write").is_none()
        );
    }

    #[test]
    fn a_denied_path_inside_a_writable_root_is_still_claimed_by_its_pattern() {
        // A writable root does not override a deny: the deny is checked first.
        let scope = scope_with(
            &["/ws"],
            &["/ws"],
            false,
            DenyPolicy::default(),
            DenyPolicy {
                subpaths: vec![PathBuf::from("/ws/gait.jsonc")],
                globs: vec![],
            },
        );
        let (path, rule) =
            classify_shell_denial(&[PathBuf::from("/ws/gait.jsonc")], &scope, "write")
                .expect("a deny inside a writable root must be claimed");
        assert_eq!(path, PathBuf::from("/ws/gait.jsonc"));
        assert_eq!(rule, "/ws/gait.jsonc");
    }

    #[test]
    fn a_read_verb_command_is_classed_as_a_read() {
        // A read verb at the front of the command is a read denial, whatever
        // the error line says (a bare `Permission denied` names no operation).
        for cmd in [
            "cat /ws/notes",
            "head -n 5 /ws/notes",
            "tail /ws/notes",
            "grep TODO /ws/notes",
            "less /ws/notes",
            "rg TODO /ws/notes",
        ] {
            assert_eq!(
                denial_dimension("/ws/notes: Permission denied", cmd),
                "read",
                "{cmd}"
            );
        }
        // A write in the command still wins over the read verb.
        assert_eq!(
            denial_dimension("/ws/notes: Permission denied", "cat /ws/notes > /ws/out"),
            "write"
        );
        // A verb that is only a substring of another word is not a read verb.
        assert_eq!(
            denial_dimension("/ws/x: Permission denied", "scatter /ws/x"),
            "write"
        );
    }

    #[test]
    fn the_dimension_follows_the_operation_in_the_line() {
        // The read markers are `cannot open|read|access`, `ls` and a read
        // verb (`cat`, `head`, ...) at the front of the command: a bare
        // `cat: ...: Permission denied` line is a read.
        assert_eq!(
            denial_dimension("cat: /ws/notes: Permission denied", "cat /ws/notes"),
            "read"
        );
        assert_eq!(
            denial_dimension(
                "touch: cannot touch '/ws/out': Permission denied",
                "touch /ws/out"
            ),
            "write"
        );
        assert_eq!(
            denial_dimension(
                "sh: 1: cannot create /ws/out: Permission denied",
                "echo x > /ws/out"
            ),
            "write"
        );
        assert_eq!(
            denial_dimension("ls: cannot open '/ws/x': Permission denied", "ls /ws/x"),
            "read"
        );
        // Default when neither side names an operation.
        assert_eq!(
            denial_dimension("/ws/x: Operation not permitted", "run /ws/x"),
            "write"
        );
    }

    #[test]
    fn a_spooled_shell_error_is_scanned_from_the_spool_tail() {
        // In production the shell tool spools stdout/stderr, so the model text
        // holds only `[exit N] [cwd: ..]`; the denial must be found in the
        // spool tail instead.
        let dir = tempfile::TempDir::new().unwrap();
        let spool = dir.path().join("shell.spool");
        let body = format!(
            "{}cat: /ws/.env: Permission denied\n",
            "noise\n".repeat(8 * 1024)
        );
        std::fs::write(&spool, &body).unwrap();
        let result = serde_json::json!({
            "output": "[exit 1] [cwd: /ws]",
            "exit_code": 1,
        });
        let scanned = denial_scan_text(&result, Some(&spool));
        assert_eq!(
            denied_paths_in_output(&scanned, "cat /ws/.env", Path::new("/ws")),
            vec![PathBuf::from("/ws/.env")]
        );
        // Only the LAST 16 KiB is scanned: a denial line buried in the head of
        // a large spool is out of reach.
        let mut big = String::from("cat: /ws/.env: Permission denied\n");
        big.push_str(&"y".repeat(32 * 1024));
        std::fs::write(&spool, &big).unwrap();
        let scanned = denial_scan_text(&result, Some(&spool));
        assert!(denied_paths_in_output(&scanned, "cat /ws/.env", Path::new("/ws")).is_empty());
        // A zero exit code means the spool is not consulted at all.
        std::fs::write(&spool, "cat: /ws/.env: Permission denied\n").unwrap();
        let ok = serde_json::json!({
            "output": "[exit 0] [cwd: /ws]",
            "exit_code": 0,
        });
        assert_eq!(denial_scan_text(&ok, Some(&spool)), "[exit 0] [cwd: /ws]");
        // A failed read yields no text — and never an error string.
        let missing = dir.path().join("absent.spool");
        assert_eq!(denial_scan_text(&result, Some(&missing)), "");
    }

    #[test]
    fn a_bind_refusal_names_the_local_bind_switch() {
        let output = concat!(
            "Traceback (most recent call last):\n",
            "OSError: [Errno 13] Permission denied while attempting to bind on port 8080\n",
        );
        let line = bind_denial_claim(output, "", false).expect("a bind refusal must be claimed");
        assert!(line.contains("bind"), "{line}");
        let hint = bind_denial_hint();
        assert!(hint.contains("sandbox.tools.shell.local_bind"), "{hint}");
        assert!(
            hint.contains("Only the user can change the sandbox config. Do not retry it; tell the user and ask."),
            "{hint}"
        );
        // The Python error form claims too.
        assert!(bind_denial_claim(
            "PermissionError: [Errno 13] Permission denied: server_bind()",
            "",
            false
        )
        .is_some());
        // Python's socket error names neither bind nor listen; the command
        // does (`s.bind(`), and that is the evidence.
        assert!(bind_denial_claim(
            "PermissionError: [Errno 13] Permission denied",
            "python3 -c \"s.bind(('127.0.0.1',0))\"",
            false
        )
        .is_some());
    }

    #[test]
    fn a_bind_refusal_is_ignored_when_local_bind_is_on() {
        let output =
            "OSError: [Errno 13] Permission denied while attempting to bind on port 8080\n";
        assert!(
            bind_denial_claim(output, "", true).is_none(),
            "local_bind=true means the sandbox is not the explanation"
        );
        assert!(bind_denial_claim(output, "", false).is_some());
    }

    #[test]
    fn a_listen_word_in_an_unrelated_permission_error_is_not_a_bind_claim() {
        // `listen` embedded in another word is not a bind refusal; neither is
        // a bare `Address` in a permission line.
        let output = concat!(
            "cat: /var/listen/config: Permission denied\n",
            "ls: cannot open '/srv/Address': Permission denied\n",
        );
        assert!(bind_denial_claim(output, "cat /var/listen/config", false).is_none());
    }

    #[test]
    fn a_bind_hint_starts_with_its_coded_prefix() {
        let hint = bind_denial_hint();
        assert!(
            hint.starts_with("error[gait.sandbox.denied_bind]: "),
            "{hint}"
        );
    }
}

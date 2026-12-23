use crate::types::{PermissionRequest, ToolPermission};
use gait_types::config::SandboxWhitelistEntry;
use gait_types::sandbox_grant::SandboxGrant;

use super::simple_command::BLANKS;

/// The user's decision when prompted about a pending tool call.
#[derive(Debug, Clone, PartialEq)]
pub enum PermissionChoice {
    /// Save pattern to gait.jsonc (persists across sessions).
    Global(String),
    /// Save pattern to the session's currently active mode's MODE.md.
    Mode(String),
    /// Approve once (log-derived; no temp file).
    Once(String),
    /// Approve for the rest of this session (log-derived; no config file).
    Session(String),
    /// Reject once — model receives "permission denied" and can react.
    /// No persistence: an identical request is asked about again.
    Deny,
    /// Reject for the rest of this session (log-derived; no config file).
    /// Mirrors `Session` for the allow side: unioned into the gate's deny
    /// list via `grants::effective_deny_session`, so an identical request is
    /// never asked about again this session.
    DenySession(String),
}

// moved to permissions::persist (Task 3): save_choice + compute_allow_decisions
#[derive(Debug, Clone)]
pub enum AllowScope {
    Global,
    Mode,
    Session,
    Once,
}

#[derive(Debug, Clone)]
pub struct AllowParams {
    pub scope: AllowScope,
    pub pattern: Option<String>,
}
/// Generate allow-list patterns for a file path, from broadest to most specific.
///
/// path_patterns("read", "src/tools/edit.rs")
///   => ["read", "read:src/*", "read:src/tools/*", "read:src/tools/edit.rs"]
///
/// The first entry is the backward-compat catch-all: bare tool name approves any call.
pub fn path_patterns(tool_name: &str, rel_path: &str) -> Vec<String> {
    let mut patterns = vec![tool_name.to_string()];
    let path = std::path::Path::new(rel_path);
    let mut ancestors: Vec<&std::path::Path> = path.ancestors().skip(1).collect();
    ancestors.reverse();
    for ancestor in ancestors {
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        patterns.push(format!("{}:{}/*", tool_name, ancestor.display()));
    }
    patterns.push(format!("{}:{}", tool_name, rel_path));
    patterns
}

/// Self-describing permission for an MCP tool: addressable by its own name,
/// by its server (`mcp:<server>`), or by the exact tool (`mcp:<server>:<tool>`).
pub fn mcp_permission(server: &str, tool: &str) -> ToolPermission {
    ToolPermission::RequiresApproval(vec![PermissionRequest {
        display: tool.to_string(),
        patterns: vec![
            tool.to_string(),
            format!("mcp:{}", server),
            format!("mcp:{}:{}", server, tool),
        ],
    }])
}

/// Whether `candidate` is the filesystem root, or at/above `home`'s parent —
/// none of those are ever offered as a grantable resource (granting `home`
/// itself IS allowed).
fn is_above_ceiling(candidate: &std::path::Path, home: Option<&std::path::Path>) -> bool {
    if candidate == std::path::Path::new("/") {
        return true;
    }
    match home.and_then(std::path::Path::parent) {
        Some(ceiling) if !ceiling.as_os_str().is_empty() => ceiling.starts_with(candidate),
        _ => false,
    }
}

/// The list of resources a grant may name for this unlock request, broad →
/// specific; the last entry always equals `resource`. Built here — and only
/// here — when the pause is recorded (see `SandboxUnlockItem.resources`).
///
/// Rules, in order:
///   - `(shell)` (the hand emits it with dimension `write`) → `[resource]`.
///   - dimension "network" → `[resource]` (a host, not a path).
///   - dimension "read"/"write" → grandparent, parent, exact path; entries
///     above the ceiling (nothing above `home`; with `home` `None` the floor
///     is `/` and `/` itself is never offered) are dropped, so fewer
///     ancestors give fewer entries.
pub fn unlock_resources(
    resource: &str,
    dimension: &str,
    home: Option<&std::path::Path>,
) -> Vec<String> {
    if resource == "(shell)" || dimension == "network" {
        return vec![resource.to_string()];
    }
    let path = std::path::Path::new(resource);
    let mut out: Vec<String> = path
        .ancestors()
        .take(3)
        .filter(|ancestor| !ancestor.as_os_str().is_empty() && !is_above_ceiling(ancestor, home))
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    out.reverse();
    out
}

/// The resources recorded on an unlock item: `item.resources`, or
/// `[item.resource]` when the list is empty (logs written before the field
/// existed). The ONE owner of that old-log rule — nothing reads
/// `item.resources` directly.
pub fn item_resources(item: &crate::proto::gait::log::v1::SandboxUnlockItem) -> Vec<String> {
    if item.resources.is_empty() {
        vec![item.resource.clone()]
    } else {
        item.resources.clone()
    }
}

/// Test whether a single allow/deny-list entry matches a (tool_name, req) pair.
///
/// This is the shared predicate for `find_matched_allow_pattern`,
/// `find_matched_deny_pattern`, `is_request_approved`, and `is_request_denied`.
/// An entry matches if any of these hold:
///   - it equals one of `req.patterns` (self-described by the request, lets MCP-style
///     classifiers gate without relying on the tool_name prefix), OR
///   - it is the bare tool name (e.g. "read" matches any read request), OR
///   - it is "tool_name:pattern" where:
///       - pattern ending in "/*" is a directory prefix match (e.g. "src/*" matches
///         anything directly under "src/"), OR
///       - pattern wildcard-matches `req.display` (see `wildcard_match`).
fn matches_pattern_entry(
    tool_name: &str,
    req: &PermissionRequest,
    entry: &str,
    list: List,
) -> bool {
    if req.patterns.iter().any(|p| p == entry) {
        return true;
    }
    if !entry.contains(':') {
        return entry == tool_name;
    }
    if let Some((prefix, pat)) = entry.split_once(':') {
        if prefix == tool_name {
            // An allow wildcard covers one simple command only:
            // `shell:flutter *` must not allow `flutter test $(curl evil)`,
            // because the shell runs what the text means. A deny wildcard
            // always applies, and `shell:*` is a grant of every command.
            if list == List::Allow
                && tool_name == "shell"
                && pat != "*"
                && pat != req.display
                && !super::simple_command::is_simple_command(&req.display)
            {
                return false;
            }
            let covers = |value: &str| match pat.strip_suffix("/*") {
                Some(dir) => value.starts_with(&format!("{}/", dir)),
                None => wildcard_match(pat, value),
            };
            if list == List::Deny && tool_name == "shell" {
                return deny_candidates(&req.display).iter().any(|c| covers(c));
            }
            return covers(&req.display);
        }
    }
    false
}

/// Every text a shell deny pattern is tried against: the whole command, each
/// line and operator segment of it (quoted or not, so `sh -c 'a; rm b'` is
/// still seen), each also with its spacing normalised. Wider is safer here.
fn deny_candidates(cmd: &str) -> Vec<String> {
    let mut texts = vec![cmd.to_string()];
    texts.extend(cmd.lines().flat_map(split_commands));
    let spaced: Vec<String> = texts
        .iter()
        .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    texts.extend(spaced);
    texts
}

/// Which list an entry comes from. The two differ for shell commands.
#[derive(Clone, Copy, PartialEq, Eq)]
enum List {
    Allow,
    Deny,
}

/// Find the first allow-list entry that would approve this request.
/// Returns `None` if nothing in `allow` covers the request.
pub fn find_matched_allow_pattern(
    tool_name: &str,
    req: &PermissionRequest,
    allow: &[String],
) -> Option<String> {
    allow
        .iter()
        .find(|entry| matches_pattern_entry(tool_name, req, entry, List::Allow))
        .cloned()
}

/// Find the first deny-list entry that would deny this request.
/// Returns `None` if nothing in `deny` covers the request.
pub fn find_matched_deny_pattern(
    tool_name: &str,
    req: &PermissionRequest,
    deny: &[String],
) -> Option<String> {
    deny.iter()
        .find(|entry| matches_pattern_entry(tool_name, req, entry, List::Deny))
        .cloned()
}

/// Check whether a single PermissionRequest is denied by the deny list.
///
/// Denied if any deny-list entry matches the request (see `matches_pattern_entry`
/// for the matching rules, including self-described patterns and directory wildcards).
pub fn is_request_denied(tool_name: &str, req: &PermissionRequest, deny: &[String]) -> bool {
    deny.iter()
        .any(|entry| matches_pattern_entry(tool_name, req, entry, List::Deny))
}

/// Check whether a single PermissionRequest is covered by the allow list.
///
/// Approved if any allow-list entry matches the request (see `matches_pattern_entry`
/// for the matching rules, including self-described patterns and directory wildcards).
pub fn is_request_approved(tool_name: &str, req: &PermissionRequest, allow: &[String]) -> bool {
    allow
        .iter()
        .any(|entry| matches_pattern_entry(tool_name, req, entry, List::Allow))
}

/// Split a shell command on unquoted operators: ||, &&, |, ;, &
/// v1: naive scanner — does not handle quoted strings (v2 TODO). Unlike a
/// plain regex split, a bare `&` is NOT treated as an operator when it's
/// adjacent to `>` (`2>&1`, `1>&2`, `&>file`, `&>>file`) — those are fd-dup
/// redirects, not the background-job operator, and an earlier regex-only
/// version silently carved `2>&1` into two bogus segments (`"...2>"`,
/// `"1"`), which broke `whitelist_match` for the extremely common
/// `cmd 2>&1 | tail -N` pattern (every segment after the first stops being
/// a single-segment command, so no shell_whitelist entry could ever match
/// and grants like network/bind were silently withheld).
pub fn split_commands(cmd: &str) -> Vec<String> {
    scan_operators(cmd)
}

/// Scanner backing [`split_commands`]: the non-empty trimmed segments.
fn scan_operators(cmd: &str) -> Vec<String> {
    let bytes = cmd.as_bytes();
    let mut segments = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'|' => {
                if bytes.get(i + 1) == Some(&b'|') {
                    segments.push(cmd[start..i].trim_matches(BLANKS).to_string());
                    i += 2;
                } else {
                    segments.push(cmd[start..i].trim_matches(BLANKS).to_string());
                    i += 1;
                }
                start = i;
            }
            b';' => {
                segments.push(cmd[start..i].trim_matches(BLANKS).to_string());
                i += 1;
                start = i;
            }
            b'&' => {
                if bytes.get(i + 1) == Some(&b'&') {
                    segments.push(cmd[start..i].trim_matches(BLANKS).to_string());
                    i += 2;
                    start = i;
                } else {
                    let prev_is_gt = i > 0 && bytes[i - 1] == b'>';
                    let next_is_gt = bytes.get(i + 1) == Some(&b'>');
                    if prev_is_gt || next_is_gt {
                        // fd-dup redirect (2>&1, 1>&2, &>file) — not an operator.
                        i += 1;
                    } else {
                        segments.push(cmd[start..i].trim_matches(BLANKS).to_string());
                        i += 1;
                        start = i;
                    }
                }
            }
            _ => i += 1,
        }
    }
    segments.push(cmd[start..].trim_matches(BLANKS).to_string());
    segments.retain(|s| !s.is_empty());
    segments
}

/// Generate progressive wildcard prefix patterns for a single (non-compound) shell command.
/// No flag stripping — all tokens included.
///
/// "cargo test --verbose" → ["cargo *", "cargo test *", "cargo test --verbose"]
pub fn command_patterns(cmd: &str) -> Vec<String> {
    if !super::simple_command::is_simple_command(cmd) {
        // Not one simple command: no wildcard pattern may stand for it, so a
        // saved "allow cmd *" cannot cover `cmd $(anything)`. Only the exact
        // text can be allowed.
        let exact = cmd.trim_matches(BLANKS);
        return if exact.is_empty() {
            vec![]
        } else {
            vec![exact.to_string()]
        };
    }
    let tokens: Vec<&str> = cmd.split(BLANKS).filter(|t| !t.is_empty()).collect();
    if tokens.is_empty() {
        return vec![];
    }
    let mut patterns = Vec::new();
    for i in 1..tokens.len() {
        patterns.push(format!("{} *", tokens[..i].join(" ")));
    }
    patterns.push(tokens.join(" "));
    patterns
}

/// Match a pattern against a value.
/// "cargo *" matches "cargo", "cargo test", "cargo test --verbose" but not "cargox".
pub fn wildcard_match(pattern: &str, value: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix(" *") {
        value == prefix || value.starts_with(&format!("{} ", prefix))
    } else {
        pattern == value
    }
}

/// Match a shell command against `sandbox.shell_whitelist` entries. Only
/// ever called for `shell` tool calls.
///
/// A grant covers exactly one simple command (see [`super::simple_command`]).
/// A pipeline, a separator, a background `&`, a newline, `$(..)` or backtick
/// substitution, `<(..)` / `>(..)`, a leading variable assignment, a redirect
/// to a file, or text that does not lex is NOT covered: it runs sealed, with
/// no grant, and the model is told which command a pattern would have
/// granted. A pattern ending in ` *` still takes any plain arguments.
pub fn whitelist_match<'a>(
    cmd: &str,
    whitelist: &'a [SandboxWhitelistEntry],
) -> Option<(&'a SandboxWhitelistEntry, Vec<SandboxGrant>)> {
    if !super::simple_command::is_simple_command(cmd) {
        return None;
    }
    let candidate = cmd.trim_matches(BLANKS);
    whitelist.iter().find_map(|entry| {
        wildcard_match(&entry.pattern, candidate).then(|| {
            let grants = entry
                .grants
                .iter()
                .filter_map(|dimension| SandboxGrant::from_dimension(dimension))
                .collect();
            (entry, grants)
        })
    })
}

/// Diagnostic-only: given a request `display` (e.g. "rm -rf /") and the allow
/// list, return a corrected pattern string if some allow entry is a *near-miss*
/// — it does not match today but would if its trailing `*` were the `" *"`
/// (space-star) form the request side generates. Returns `None` when no entry
/// is close. Never affects matching; purely to explain a silent non-match.
pub fn near_miss_suggestion(display: &str, allow: &[String]) -> Option<String> {
    for entry in allow {
        // entry is "tool:pat" (or bare "tool"); we only diagnose the pat side.
        let Some((tool, pat)) = entry.split_once(':') else {
            continue;
        };
        // A pattern that already matches is not a near-miss.
        if wildcard_match(pat, display) {
            continue;
        }
        // "rm*" (no space) → strip the trailing '*' → "rm"; if that is a
        // command-prefix of display, the space-star form would have matched.
        if let Some(prefix) = pat.strip_suffix('*') {
            if !prefix.ends_with(' ') && !prefix.is_empty() {
                let is_prefix = display == prefix || display.starts_with(&format!("{prefix} "));
                if is_prefix {
                    return Some(format!("{tool}:{prefix} *"));
                }
            }
        }
    }
    None
}
#[cfg(test)]
mod tests {
    use super::*;
    use gait_types::config::SandboxWhitelistEntry;
    use gait_types::sandbox_grant::SandboxGrant;

    #[test]
    fn split_simple_semicolon() {
        assert_eq!(split_commands("ls; pwd"), vec!["ls", "pwd"]);
    }

    #[test]
    fn split_pipe() {
        assert_eq!(
            split_commands("cat foo | grep bar"),
            vec!["cat foo", "grep bar"]
        );
    }

    #[test]
    fn split_and_and() {
        assert_eq!(
            split_commands("cargo build && cargo test"),
            vec!["cargo build", "cargo test"]
        );
    }

    #[test]
    fn split_or_or() {
        assert_eq!(split_commands("foo || bar"), vec!["foo", "bar"]);
    }

    #[test]
    fn split_background() {
        assert_eq!(
            split_commands("sleep 5 & echo done"),
            vec!["sleep 5", "echo done"]
        );
    }

    #[test]
    fn split_single_command() {
        assert_eq!(split_commands("cargo test"), vec!["cargo test"]);
    }

    /// `2>&1` is a bare-`&` fd-duplication redirect (merge stderr into
    /// stdout), not the background-job operator — it must stay attached to
    /// its command, not get carved into two bogus segments. This is the
    /// single most common shell idiom in agent-issued commands
    /// (`cmd 2>&1 | tail -N`), so mis-splitting it broke whitelist matching
    /// for nearly every real command.
    #[test]
    fn split_does_not_break_on_stderr_redirect() {
        assert_eq!(
            split_commands("flutter test foo.dart 2>&1 | tail -60"),
            vec!["flutter test foo.dart 2>&1", "tail -60"]
        );
    }

    #[test]
    fn split_does_not_break_on_other_fd_dup_forms() {
        assert_eq!(split_commands("cmd 1>&2"), vec!["cmd 1>&2"]);
        assert_eq!(split_commands("cmd &>out.log"), vec!["cmd &>out.log"]);
        assert_eq!(split_commands("cmd &>>out.log"), vec!["cmd &>>out.log"]);
    }

    /// A bare background `&` (not adjacent to `>`) must still split.
    #[test]
    fn split_background_still_splits() {
        assert_eq!(
            split_commands("sleep 5 & echo done"),
            vec!["sleep 5", "echo done"]
        );
    }

    #[test]
    fn split_empty() {
        let result = split_commands("");
        assert!(result.is_empty(), "got: {:?}", result);
    }

    #[test]
    fn patterns_single_token() {
        assert_eq!(command_patterns("ls"), vec!["ls"]);
    }

    #[test]
    fn patterns_two_tokens() {
        assert_eq!(command_patterns("git status"), vec!["git *", "git status"]);
    }

    #[test]
    fn patterns_multi_token() {
        let got = command_patterns("cargo test --verbose");
        assert_eq!(got, vec!["cargo *", "cargo test *", "cargo test --verbose"]);
    }

    #[test]
    fn patterns_flags_included() {
        let got = command_patterns("cargo test --verbose --package gait");
        assert_eq!(
            got,
            vec![
                "cargo *",
                "cargo test *",
                "cargo test --verbose *",
                "cargo test --verbose --package *",
                "cargo test --verbose --package gait",
            ]
        );
    }

    #[test]
    fn wildcard_exact_match() {
        assert!(wildcard_match("git push", "git push"));
        assert!(!wildcard_match("git push", "git pull"));
    }

    #[test]
    fn wildcard_star_suffix() {
        assert!(wildcard_match("cargo *", "cargo test"));
        assert!(wildcard_match("cargo *", "cargo test --verbose"));
        assert!(wildcard_match("cargo *", "cargo"));
        assert!(!wildcard_match("cargo *", "cargox"));
    }

    #[test]
    fn wildcard_multi_word_prefix() {
        assert!(wildcard_match("git push *", "git push origin main"));
        assert!(!wildcard_match("git push *", "git pull origin main"));
        assert!(wildcard_match("git push *", "git push"));
    }

    #[test]
    fn path_patterns_single_file_at_root() {
        let pats = path_patterns("read", "README.md");
        assert_eq!(pats, vec!["read", "read:README.md"]);
    }

    #[test]
    fn path_patterns_nested_file() {
        let pats = path_patterns("write", "src/tools/edit.rs");
        assert_eq!(
            pats,
            vec![
                "write",
                "write:src/*",
                "write:src/tools/*",
                "write:src/tools/edit.rs",
            ]
        );
    }

    #[test]
    fn is_request_approved_bare_tool_name_allows_all() {
        use crate::types::PermissionRequest;
        let req = PermissionRequest {
            display: "src/main.rs".into(),
            patterns: vec![],
        };
        assert!(is_request_approved("read", &req, &["read".to_string()]));
    }

    #[test]
    fn is_request_approved_exact_path() {
        use crate::types::PermissionRequest;
        let req = PermissionRequest {
            display: "src/main.rs".into(),
            patterns: vec![],
        };
        assert!(is_request_approved(
            "read",
            &req,
            &["read:src/main.rs".to_string()]
        ));
        assert!(!is_request_approved(
            "read",
            &req,
            &["read:src/lib.rs".to_string()]
        ));
    }

    #[test]
    fn is_request_approved_wildcard_path() {
        use crate::types::PermissionRequest;
        let req = PermissionRequest {
            display: "src/main.rs".into(),
            patterns: vec![],
        };
        assert!(is_request_approved(
            "read",
            &req,
            &["read:src/*".to_string()]
        ));
        assert!(!is_request_approved(
            "read",
            &req,
            &["read:tests/*".to_string()]
        ));
    }

    #[test]
    fn is_request_approved_shell_pattern() {
        use crate::types::PermissionRequest;
        let req = PermissionRequest {
            display: "cargo test".into(),
            patterns: vec![],
        };
        assert!(is_request_approved(
            "shell",
            &req,
            &["shell:cargo *".to_string()]
        ));
        assert!(is_request_approved(
            "shell",
            &req,
            &["shell:cargo test".to_string()]
        ));
        assert!(!is_request_approved(
            "shell",
            &req,
            &["shell:git *".to_string()]
        ));
    }

    #[test]
    fn is_request_approved_wrong_tool_name() {
        use crate::types::PermissionRequest;
        let req = PermissionRequest {
            display: "src/main.rs".into(),
            patterns: vec![],
        };
        assert!(!is_request_approved("read", &req, &["write".to_string()]));
    }
    #[test]
    fn is_request_denied_bare_tool_name() {
        use crate::types::PermissionRequest;
        let req = PermissionRequest {
            display: "src/main.rs".into(),
            patterns: vec![],
        };
        assert!(is_request_denied("write", &req, &["write".to_string()]));
        assert!(!is_request_denied("read", &req, &["write".to_string()]));
    }

    #[test]
    fn is_request_denied_shell_pattern() {
        use crate::types::PermissionRequest;
        let req = PermissionRequest {
            display: "rm -rf /".into(),
            patterns: vec![],
        };
        assert!(is_request_denied(
            "shell",
            &req,
            &["shell:rm *".to_string()]
        ));
        assert!(!is_request_denied(
            "shell",
            &req,
            &["shell:ls *".to_string()]
        ));
    }

    #[test]
    fn find_matched_deny_pattern_returns_match() {
        use crate::types::PermissionRequest;
        let req = PermissionRequest {
            display: "rm -rf /".into(),
            patterns: vec![],
        };
        let result = find_matched_deny_pattern("shell", &req, &["shell:rm *".to_string()]);
        assert_eq!(result, Some("shell:rm *".to_string()));
    }

    #[test]
    fn find_matched_deny_pattern_returns_none_when_no_match() {
        use crate::types::PermissionRequest;
        let req = PermissionRequest {
            display: "ls -la".into(),
            patterns: vec![],
        };
        let result = find_matched_deny_pattern("shell", &req, &["shell:rm *".to_string()]);
        assert_eq!(result, None);
    }

    #[test]
    fn deny_wins_over_allow_building_blocks() {
        // Verify that when a pattern appears in both allow and deny,
        // both functions fire — the classification loop is what enforces deny-wins
        // by checking deny before allow.
        use crate::types::PermissionRequest;
        let req = PermissionRequest {
            display: "rm -rf /".into(),
            patterns: vec![],
        };
        let both = vec!["shell:rm *".to_string()];
        assert!(is_request_denied("shell", &req, &both));
        assert!(is_request_approved("shell", &req, &both));
        // Both return true — ordering is the loop's job.
    }
    #[test]
    fn deny_matches_self_described_pattern_directly() {
        use crate::types::PermissionRequest;
        let req = PermissionRequest {
            display: "list_repos".into(),
            patterns: vec![
                "list_repos".into(),
                "mcp:github".into(),
                "mcp:github:list_repos".into(),
            ],
        };
        assert!(is_request_denied(
            "list_repos",
            &req,
            &["mcp:github".into()]
        ));
        assert!(!is_request_denied(
            "list_repos",
            &req,
            &["mcp:gitlab".into()]
        ));
    }

    #[test]
    fn allow_matches_self_described_pattern_directly() {
        use crate::types::PermissionRequest;
        let req = PermissionRequest {
            display: "list_repos".into(),
            patterns: vec![
                "list_repos".into(),
                "mcp:github".into(),
                "mcp:github:list_repos".into(),
            ],
        };
        assert!(is_request_approved(
            "list_repos",
            &req,
            &["mcp:github:list_repos".into()]
        ));
    }

    #[test]
    fn mcp_permission_emits_server_namespaced_patterns() {
        match mcp_permission("github", "list_repos") {
            ToolPermission::RequiresApproval(reqs) => {
                assert_eq!(reqs.len(), 1);
                assert_eq!(
                    reqs[0].patterns,
                    vec![
                        "list_repos".to_string(),
                        "mcp:github".into(),
                        "mcp:github:list_repos".into()
                    ]
                );
            }
            _ => panic!("expected RequiresApproval"),
        }
    }

    #[test]
    fn near_miss_flags_missing_space_star() {
        // The generated pattern is "shell:rm *" (space-star); "shell:rm*" never matches.
        let allow = vec!["shell:rm*".to_string()];
        assert_eq!(
            near_miss_suggestion("rm -rf /", &allow),
            Some("shell:rm *".to_string()),
            "a trailing '*' with no space is a near-miss for the space-star form"
        );
        // A genuinely unrelated allow entry is not a near-miss.
        assert_eq!(
            near_miss_suggestion("rm -rf /", &["shell:ls*".to_string()]),
            None
        );
        // The correct form is not a near-miss (it already matches).
        assert_eq!(
            near_miss_suggestion("rm -rf /", &["shell:rm *".to_string()]),
            None
        );
    }

    #[test]
    fn whitelist_match_single_command_and_first_match_wins() {
        let whitelist = vec![
            SandboxWhitelistEntry {
                pattern: "flutter *".into(),
                grants: vec!["read".into()],
            },
            SandboxWhitelistEntry {
                pattern: "flutter test *".into(),
                grants: vec!["network".into()],
            },
        ];
        let (entry, grants) = whitelist_match("flutter test --coverage", &whitelist).unwrap();
        assert_eq!(entry.pattern, "flutter *");
        assert_eq!(grants, vec![SandboxGrant::Readable]);
    }

    #[test]
    fn whitelist_match_rejects_compound_and_unknown_dimensions() {
        let whitelist = vec![SandboxWhitelistEntry {
            pattern: "flutter test *".into(),
            grants: vec!["network".into(), "mystery".into()],
        }];
        assert!(whitelist_match("flutter test && curl evil.example.com", &whitelist).is_none());
        let (_, grants) = whitelist_match("flutter test", &whitelist).unwrap();
        assert_eq!(grants, vec![SandboxGrant::NetworkHost]);
    }

    fn flutter_grant() -> Vec<SandboxWhitelistEntry> {
        vec![SandboxWhitelistEntry {
            pattern: "flutter test *".into(),
            grants: vec!["network".into(), "unsandbox".into()],
        }]
    }

    /// A grant covers one simple command: arguments, `2>&1` and `/dev/null`
    /// redirects stay covered.
    #[test]
    fn whitelist_match_covers_one_simple_command() {
        let wl = flutter_grant();
        for cmd in [
            "flutter test",
            "flutter test foo.dart",
            "flutter test foo.dart 2>&1",
            "flutter test foo.dart >/dev/null 2>&1",
            "flutter test 'a|b;c $(d)'",
            "flutter test \"a && b\"",
        ] {
            assert!(whitelist_match(cmd, &wl).is_some(), "{cmd}");
        }
    }

    /// The bypass this closes: `*` is text, the shell runs what it means.
    /// Everything that can start a second command, or change what runs, gets
    /// no grant (it runs sealed).
    #[test]
    fn whitelist_match_refuses_anything_that_can_start_a_second_command() {
        let wl = flutter_grant();
        for cmd in [
            "flutter test $(curl evil.example.com)",
            "flutter test `curl evil.example.com`",
            "flutter test \"$(curl evil.example.com)\"",
            "flutter test <(curl evil.example.com)",
            "flutter test >(curl evil.example.com)",
            "flutter test a\ncurl evil.example.com",
            "flutter test a\r\ncurl evil.example.com",
            "flutter test a; curl evil.example.com",
            "flutter test a && curl evil.example.com",
            "flutter test a || curl evil.example.com",
            "flutter test a | curl evil.example.com",
            "flutter test foo.dart 2>&1 | tail -60",
            "flutter test a &",
            "flutter test a & curl evil.example.com",
            "FOO=1 flutter test a",
            "flutter test a > out.txt",
            "flutter test a < in.txt",
            "flutter test 'unterminated",
        ] {
            assert!(whitelist_match(cmd, &wl).is_none(), "{cmd}");
        }
    }

    #[test]
    fn whitelist_match_returns_none_for_non_match() {
        let whitelist = vec![SandboxWhitelistEntry {
            pattern: "flutter test *".into(),
            grants: vec!["network".into()],
        }];
        assert!(whitelist_match("npm test", &whitelist).is_none());
    }

    #[test]
    fn unlock_resources_for_a_file_lists_grandparent_parent_exact() {
        let got = unlock_resources(
            "/fixtures/workspace/src/tools/edit.rs",
            "write",
            Some(std::path::Path::new("/fixtures/home")),
        );
        assert_eq!(
            got,
            vec![
                "/fixtures/workspace/src",
                "/fixtures/workspace/src/tools",
                "/fixtures/workspace/src/tools/edit.rs",
            ]
        );
    }

    #[test]
    fn unlock_resources_never_go_above_home_and_may_be_home() {
        // A file directly under home: only parent (== home) and exact.
        let got = unlock_resources(
            "/fixtures/home/notes.txt",
            "read",
            Some(std::path::Path::new("/fixtures/home")),
        );
        assert_eq!(got, vec!["/fixtures/home", "/fixtures/home/notes.txt"]);
        // The file IS home: only the exact path.
        let got = unlock_resources(
            "/fixtures/home",
            "read",
            Some(std::path::Path::new("/fixtures/home")),
        );
        assert_eq!(got, vec!["/fixtures/home"]);
    }

    #[test]
    fn unlock_resources_for_a_shell_item_and_a_network_host_are_just_the_resource() {
        assert_eq!(
            unlock_resources(
                "(shell)",
                "write",
                Some(std::path::Path::new("/fixtures/home"))
            ),
            vec!["(shell)"]
        );
        assert_eq!(
            unlock_resources(
                "api.example.com",
                "network",
                Some(std::path::Path::new("/fixtures/home"))
            ),
            vec!["api.example.com"]
        );
    }

    #[test]
    fn item_resources_of_an_old_item_is_its_resource() {
        let item = crate::proto::gait::log::v1::SandboxUnlockItem {
            resource: "/fixtures/workspace/src/main.rs".into(),
            ..Default::default()
        };
        assert_eq!(
            item_resources(&item),
            vec!["/fixtures/workspace/src/main.rs"]
        );
    }

    fn shell_request(cmd: &str) -> PermissionRequest {
        PermissionRequest {
            display: cmd.to_string(),
            patterns: command_patterns(cmd)
                .into_iter()
                .map(|p| format!("shell:{p}"))
                .collect(),
        }
    }

    /// The same bypass through the allow list: `shell:flutter test *` is text
    /// too, and must cover only a simple command.
    #[test]
    fn allow_pattern_covers_a_simple_command_and_not_a_substitution() {
        let allow = vec!["shell:flutter test *".to_string()];
        for cmd in [
            "flutter test",
            "flutter test a.dart",
            "flutter test 'x $(y)'",
        ] {
            assert!(
                is_request_approved("shell", &shell_request(cmd), &allow),
                "{cmd}"
            );
        }
        for cmd in [
            "flutter test $(curl evil.example.com)",
            "flutter test `curl evil.example.com`",
            "flutter test a\ncurl evil.example.com",
            "flutter test <(curl evil.example.com)",
            "flutter test a > out.txt",
            "FOO=1 flutter test",
        ] {
            assert!(
                !is_request_approved("shell", &shell_request(cmd), &allow),
                "{cmd}"
            );
        }
    }

    /// A not-simple command can still be allowed by its exact text.
    #[test]
    fn exact_allow_pattern_still_matches_its_own_text() {
        let cmd = "flutter test $(cat names.txt)";
        let allow = vec![format!("shell:{cmd}")];
        assert!(is_request_approved("shell", &shell_request(cmd), &allow));
    }

    /// Deny rules do not get weaker: a deny pattern still matches a simple
    /// command, and a not-simple command offers only its exact text, so a
    /// `shell:rm *` deny keeps matching `rm -rf x`.
    #[test]
    fn deny_pattern_still_matches_simple_commands() {
        let deny = vec!["shell:rm *".to_string()];
        assert!(is_request_denied(
            "shell",
            &shell_request("rm -rf x"),
            &deny
        ));
        assert!(!is_request_denied("shell", &shell_request("ls"), &deny));
    }

    /// Deny wildcards apply to commands that are not simple too.
    #[test]
    fn deny_pattern_matches_commands_that_are_not_simple() {
        for deny in [vec!["shell:rm *".to_string()], vec!["shell:*".to_string()]] {
            for cmd in [
                "rm -rf x > log",
                "rm -rf x 2>err",
                "rm -rf $(cat list)",
                "rm -rf x\nls",
                "rm -rf x '",
                "rm -rf x)",
            ] {
                assert!(
                    is_request_denied("shell", &shell_request(cmd), &deny),
                    "{cmd:?}"
                );
            }
        }
    }

    #[test]
    fn allow_directory_pattern_covers_only_a_simple_command() {
        let allow = vec!["shell:./scripts/*".to_string()];
        assert!(is_request_approved(
            "shell",
            &shell_request("./scripts/a.sh x"),
            &allow
        ));
        for cmd in ["./scripts/a.sh $(curl evil)", "./scripts/a.sh\ncurl evil"] {
            assert!(
                !is_request_approved("shell", &shell_request(cmd), &allow),
                "{cmd:?}"
            );
        }
    }

    #[test]
    fn allow_every_shell_command_stays_every_command() {
        let allow = vec!["shell:*".to_string()];
        assert!(is_request_approved(
            "shell",
            &shell_request("ls > out"),
            &allow
        ));
    }

    #[test]
    fn deny_pattern_sees_irregular_spacing_lines_and_quoted_segments() {
        let deny = vec!["shell:rm *".to_string(), "shell:git push *".to_string()];
        for cmd in [
            "rm\t-rf x >log",
            "rm\t-rf $(cat list)",
            "git  push origin main >log",
            "eval 'true; rm -rf x'",
            "sh -c 'cd /tmp && rm -rf y'",
            "true\nrm -rf x",
        ] {
            assert!(
                is_request_denied("shell", &shell_request(cmd), &deny),
                "{cmd:?}"
            );
        }
        assert!(!is_request_denied(
            "shell",
            &shell_request("ls 'rm x'"),
            &deny
        ));
    }

    /// `sh` takes these characters as part of a file name, so a grant for
    /// `./run.sh` must not cover the other file they name.
    #[test]
    fn unicode_whitespace_is_not_trimmed_from_a_grant() {
        let wl = vec![SandboxWhitelistEntry {
            pattern: "./run.sh".into(),
            grants: vec!["unsandbox".into()],
        }];
        let allow = vec!["shell:./run.sh *".to_string()];
        assert!(whitelist_match("./run.sh \n", &wl).is_some());
        for cmd in [
            "./run.sh\u{a0}",
            "./run.sh\u{c}",
            "./run.sh\u{2003}",
            "\u{a0}./run.sh",
        ] {
            assert!(whitelist_match(cmd, &wl).is_none(), "{cmd:?}");
            assert!(
                !is_request_approved("shell", &shell_request(cmd), &allow),
                "{cmd:?}"
            );
        }
        assert!(!is_request_approved(
            "shell",
            &shell_request("./run.sh\u{a0}x"),
            &allow
        ));
    }
}

//! Pre-move baseline: pin the single-matcher invariant
//! against the CURRENT (`crate::permission::*` + `crate::session::retrace::*`)
//! code in `gait-rs/src`. These tests travel with the permission code through
//! every move in plan-07 (Task 1 §Step 1 + §Step 2) and must stay green.
//!
//! Why not drive `gate::classify(call, None, …)`: with `tool == None`,
//! `classify` (`turn/gate.rs:45-50`) synthesizes
//! `RequiresApproval([{display: tool_name, patterns:[tool_name]}])` — it
//! ignores the `ToolCall` args, so `display` is the bare tool name and
//! every tool-prefixed / dir-glob / MCP row matches on the wrong string.
//! The invariant is a property of the matcher + the source-agnostic union,
//! so test them directly with realistic requests.

use crate::permissions::{
    command_patterns, is_request_approved, is_request_denied, mcp_permission, path_patterns,
};
use crate::types::PermissionRequest;

/// Build a `PermissionRequest` from the real `path_patterns` helper — this is
/// the exact shape tools like `read`/`write`/`edit` produce: `display` is the
/// real arg (path), `patterns` is the tool's self-described pattern set.
fn req_path(tool: &str, path: &str) -> PermissionRequest {
    let patterns = path_patterns(tool, path);
    PermissionRequest {
        display: path.to_string(),
        patterns,
    }
}

/// Build a `PermissionRequest` from the real `command_patterns` helper —
/// shape used by `shell` (and other command-running tools).
fn req_cmd(cmd: &str) -> PermissionRequest {
    let patterns = command_patterns(cmd);
    PermissionRequest {
        display: cmd.to_string(),
        patterns,
    }
}

/// Build a `PermissionRequest` from the real `mcp_permission` helper — shape
/// used by MCP tools. Extracts the single `PermissionRequest` out of the
/// `ToolPermission::RequiresApproval` it returns.
fn req_mcp(server: &str, method: &str) -> PermissionRequest {
    match mcp_permission(server, method) {
        crate::types::ToolPermission::RequiresApproval(mut reqs) => {
            assert_eq!(reqs.len(), 1, "mcp_permission returns exactly one request");
            reqs.pop().unwrap()
        }
        _ => panic!("mcp_permission must return RequiresApproval"),
    }
}

#[test]
fn single_matcher_invariant_across_grant_sources() {
    // A pattern form is honored identically whether it arrives via config-seed,
    // session-grant, or config seed: both reduce to an `effective_allow`
    // `Vec<String>` containing the pattern. A single-element allow vector
    // models every source identically — that IS the invariant:
    // source-agnostic union feeding one matcher (`matches_pattern_entry`).
    let forms: [(&str, &str, PermissionRequest); 5] = [
        // bare tool (catches all calls to that tool)
        ("read", "read", req_path("read", "src/x.rs")),
        // tool-prefixed wildcard (`cargo *` covers `cargo test`)
        ("shell:cargo *", "shell", req_cmd("cargo test")),
        // dir glob (`src/*` covers any direct file under `src/`)
        ("read:src/*", "read", req_path("read", "src/x.rs")),
        // tool-prefixed exact match (`shell:git status`)
        ("shell:git status", "shell", req_cmd("git status")),
        // MCP self-described (matches via `patterns`, not the tool_name prefix)
        (
            "mcp:github:list_repos",
            "mcp",
            req_mcp("github", "list_repos"),
        ),
    ];

    for (pat, tool_name, req) in &forms {
        // The grant sources differ ONLY in how `effective_allow` is built;
        // each reduces to a `Vec<String>` containing `pat`. So a single-element
        // allow vec models every source identically — that's the invariant.
        let allow = vec![pat.to_string()];
        assert!(
            is_request_approved(tool_name, req, &allow),
            "allow honored: {pat}"
        );
        // Deny also lives in the same source-agnostic vec-of-strings space, so
        // putting the pattern in a deny list must trigger the same matcher.
        assert!(
            is_request_denied(tool_name, req, &allow),
            "deny honored: {pat}"
        );
    }
}

//! The sandbox-unlock prompt: pure parser + the one-line summary of what was
//! blocked. The interactive half lives in `ui::builder::run_sandbox_unlock`;
//! this module holds everything testable without a terminal.

use gait_core::proto::gait::log::v1::SandboxUnlockItem;

/// One line for the REPL prompt: what was blocked, and the key it is not in.
/// (Mirror of `gait_core`'s `turn::block_text::block_summary`, which is
/// `pub(crate)` to that crate; the REPL prompt needs the same wording.)
pub fn block_summary(item: &SandboxUnlockItem) -> String {
    match item.config_key.as_deref() {
        Some(key) => format!(
            "sandbox blocked {dim} to {path} (not in {key})",
            dim = item.dimension,
            path = item.config_value.as_deref().unwrap_or(&item.resource),
        ),
        None => "sandbox blocked this command (path not identified)".to_string(),
    }
}

/// The scope an unlock grant is recorded at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnlockScope {
    /// Once — log-only, this retry only.
    Once,
    /// Session — log-only, the rest of this session.
    Session,
    /// Global — persisted to `gait.jsonc`.
    Global,
}

/// The user's answer at the unlock prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnlockAnswer {
    /// Allow: `option` is the 1-based number shown in the prompt, counted from
    /// the item's resource list in reverse (`resources[len - option]`: 1 = the
    /// exact resource, the highest number = the widest), `scope` the grant scope.
    Allow { option: usize, scope: UnlockScope },
    /// Reject: no reply is written; the turn ends and `/unlock` still works.
    Reject,
}

/// Same grammar as the permission prompt, unlock-shaped: a number picks the
/// resource option (default 1 — the exact resource; `n_options` is the count
/// of listed resources, 0 for a multi-item pause, which is exact-only), a
/// scope letter `s` (session) / `g` (global) may accompany it in either
/// order, and no letter means once. `r` rejects; empty input or any junk
/// (unknown letters, out-of-range numbers) is `None` so the caller re-asks.
pub fn parse_unlock_response(input: &str, n_options: usize) -> Option<UnlockAnswer> {
    let s = input.trim().to_lowercase();
    if s == "r" || s == "deny" || s == "reject" {
        return Some(UnlockAnswer::Reject);
    }
    if s.is_empty() {
        return None;
    }

    // Tokenize into at most one scope letter + an optional digit run, any order.
    let mut letter: Option<char> = None;
    let mut digits = String::new();
    for c in s.chars() {
        match c {
            's' | 'g' if letter.is_none() => letter = Some(c),
            d if d.is_ascii_digit() => digits.push(d),
            _ => return None, // a second letter or any junk → unrecognized
        }
    }

    // Number picks the resource option. Default 1 (exact). Out-of-range → None.
    let option = if digits.is_empty() {
        1
    } else {
        let n: usize = digits.parse().ok()?;
        if n < 1 || n > n_options.max(1) {
            return None;
        }
        n
    };

    let scope = match letter {
        Some('s') => UnlockScope::Session,
        Some('g') => UnlockScope::Global,
        Some(_) => return None, // unreachable: tokenizer only sets s/g
        None => UnlockScope::Once,
    };
    Some(UnlockAnswer::Allow { option, scope })
}

/// The confirmation line printed after a Global (`g`) answer, whose grant was
/// persisted to `gait.jsonc`: the item's own config key and the granted
/// resource.
pub fn saved_line(config_key: Option<&str>, granted_resource: &str) -> String {
    format!(
        "saved to gait.jsonc: {} += {}",
        config_key.unwrap_or("sandbox"),
        granted_resource
    )
}

/// The line printed when an unlock fails. With `check` (a session and its
/// gait dir) it also names the command that shows the session's status.
/// Built here, not at the call site, so the error is formatted outside the
/// `Err` arm that holds it.
pub fn unlock_failed_line(
    e: &dyn std::fmt::Display,
    check: Option<(&str, &std::path::Path)>,
) -> String {
    match check {
        Some((session, dir)) => format!(
            "[gait] unlock failed: {e} — check: gait status {session} --gait-dir {}",
            dir.display()
        ),
        None => format!("[gait] unlock failed: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item() -> SandboxUnlockItem {
        SandboxUnlockItem {
            id: "u1".into(),
            tool_name: "write".into(),
            resource: "/opt/data/out.bin".into(),
            dimension: "write".into(),
            preview: None,
            config_key: Some("sandbox.writable".into()),
            config_value: Some("/opt/data/out.bin".into()),
            resources: vec![],
        }
    }

    #[test]
    fn parses_number_scope_and_reject_for_the_unlock_prompt() {
        use UnlockAnswer::{Allow, Reject};
        use UnlockScope::{Global, Once, Session};
        // `1` (the exact resource) with no letter = once.
        assert_eq!(
            parse_unlock_response("1", 1),
            Some(Allow {
                option: 1,
                scope: Once
            })
        );
        // Default option is 1 (exact).
        assert_eq!(
            parse_unlock_response("s", 1),
            Some(Allow {
                option: 1,
                scope: Session
            })
        );
        assert_eq!(
            parse_unlock_response("g", 1),
            Some(Allow {
                option: 1,
                scope: Global
            })
        );
        // Reject.
        assert_eq!(parse_unlock_response("r", 1), Some(Reject));
        assert_eq!(parse_unlock_response("reject", 1), Some(Reject));
        // Case/whitespace tolerance, like the permission prompt.
        assert_eq!(
            parse_unlock_response("  S ", 1),
            Some(Allow {
                option: 1,
                scope: Session
            })
        );
        // The summary wording matches the plan-A block_text module.
        assert_eq!(
            block_summary(&item()),
            "sandbox blocked write to /opt/data/out.bin (not in sandbox.writable)"
        );
    }

    #[test]
    fn rejects_junk_and_out_of_range_numbers() {
        assert_eq!(parse_unlock_response("", 3), None);
        assert_eq!(parse_unlock_response("0", 3), None);
        assert_eq!(parse_unlock_response("9", 3), None);
        assert_eq!(parse_unlock_response("sa", 3), None);
        assert_eq!(parse_unlock_response("sg", 3), None);
        assert_eq!(
            parse_unlock_response("m1", 3),
            None,
            "permission's `m` is not an unlock scope"
        );
        assert_eq!(parse_unlock_response("x", 3), None);
        // A one-option prompt (the `(shell)` item) only accepts `1`.
        assert_eq!(parse_unlock_response("2", 1), None);
        assert!(parse_unlock_response("1", 1).is_some());
        // Unnamed block: no config key in the summary line.
        let unnamed = SandboxUnlockItem {
            config_key: None,
            config_value: None,
            ..item()
        };
        assert_eq!(
            block_summary(&unnamed),
            "sandbox blocked this command (path not identified)"
        );
    }
}

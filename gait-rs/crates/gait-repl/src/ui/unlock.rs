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
    /// Allow: `option` is the 1-based width option shown in the prompt
    /// (1 = exact, then progressively wider), `scope` the grant scope.
    Allow { option: usize, scope: UnlockScope },
    /// Reject: no reply is written; the turn ends and `/unlock` still works.
    Reject,
}

/// Same grammar as the permission prompt, unlock-shaped: a number picks the
/// width option (default 1), a scope letter `s` (session) / `g` (global)
/// may accompany it in either order, and no letter means once. `r` rejects;
/// empty input or any junk (unknown letters, out-of-range numbers) is `None`
/// so the caller re-asks.
///   `2` → once-width-2 · `s2`/`2s` → session-width-2 · `g` → global-width-1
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

    // Number picks the width option. Default 1 (exact). Out-of-range → None.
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
/// persisted to `gait.jsonc`.
pub fn saved_line(item: &SandboxUnlockItem, granted_resource: &str) -> String {
    format!(
        "saved to gait.jsonc: {} += {}",
        item.config_key.as_deref().unwrap_or("sandbox"),
        granted_resource
    )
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
        // A number picks the width; no letter = once.
        assert_eq!(
            parse_unlock_response("1", 3),
            Some(Allow {
                option: 1,
                scope: Once
            })
        );
        assert_eq!(
            parse_unlock_response("3", 3),
            Some(Allow {
                option: 3,
                scope: Once
            })
        );
        // Default width is 1.
        assert_eq!(
            parse_unlock_response("s", 3),
            Some(Allow {
                option: 1,
                scope: Session
            })
        );
        assert_eq!(
            parse_unlock_response("g", 3),
            Some(Allow {
                option: 1,
                scope: Global
            })
        );
        // Scope letter either order with the number.
        assert_eq!(
            parse_unlock_response("s2", 3),
            Some(Allow {
                option: 2,
                scope: Session
            })
        );
        assert_eq!(
            parse_unlock_response("2s", 3),
            Some(Allow {
                option: 2,
                scope: Session
            })
        );
        assert_eq!(
            parse_unlock_response("2g", 3),
            Some(Allow {
                option: 2,
                scope: Global
            })
        );
        // Reject.
        assert_eq!(parse_unlock_response("r", 3), Some(Reject));
        assert_eq!(parse_unlock_response("reject", 3), Some(Reject));
        // Case/whitespace tolerance, like the permission prompt.
        assert_eq!(
            parse_unlock_response("  S ", 3),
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

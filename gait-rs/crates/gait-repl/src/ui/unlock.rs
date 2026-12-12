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

/// The lines to print after `unlock()` returned `Ok`: every non-fatal warning
/// first, then — only for grants that really landed in `gait.jsonc`
/// (`persisted_grants > 0`) — one `saved to gait.jsonc` line per reply item,
/// each naming that item's OWN `config_key` and granted resource.
///
/// A failed persist is not an error at the op boundary: `unlock` returns `Ok`
/// with warnings and `persisted_grants == 0`. Printing the saved line off the
/// scope alone would then announce a save that never happened, so the count
/// gates it.
pub fn unlock_outcome_lines(
    items: &[SandboxUnlockItem],
    outcome: &gait_ops::permission::UnlockOutcome,
) -> Vec<String> {
    let mut out: Vec<String> = outcome
        .warnings
        .iter()
        .map(|w| format!("[gait] unlock: {w}"))
        .collect();
    if outcome.persisted_grants == 0 {
        return out;
    }
    for reply in &outcome.reply_items {
        let Some(item) = items.iter().find(|i| i.id == reply.id) else {
            continue;
        };
        let granted = reply.resource.as_deref().unwrap_or(item.resource.as_str());
        out.push(saved_line(item, granted));
    }
    out
}

/// One width choice the pause prompt offers: the [`Width`] the answer maps to
/// and the label to show next to its number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WidthOption {
    pub width: gait_ops::permission::Width,
    pub label: String,
}

/// The width options a pause can offer, in prompt order (index + 1 is the
/// number the user types). Option 1 is always exact. A wider option is offered
/// only when EVERY item in the pause can be widened to it — the one answer
/// applies to every item, so a single non-path resource (e.g. `(shell)`) or a
/// shallower path leaves exact as the only choice. Same rule the ACP dialog
/// applies.
pub fn pause_width_options(items: &[SandboxUnlockItem]) -> Vec<WidthOption> {
    use gait_ops::permission::Width;
    let Some(first) = items.first() else {
        return Vec::new();
    };
    let exact = if items.len() == 1 {
        first.resource.clone()
    } else {
        format!("all {} items, each at its own path", items.len())
    };
    let mut out = vec![WidthOption {
        width: Width::Exact,
        label: exact,
    }];
    for (width, words) in [
        (Width::Parent, "one level up"),
        (Width::Grandparent, "two levels up"),
    ] {
        let widened: Option<Vec<String>> = items
            .iter()
            .map(|i| gait_ops::permission::item_resource_at_width(i, width).ok())
            .collect();
        // A level that any item cannot reach ends the ladder: no item can be
        // widened two levels up without first being widenable one level up.
        let Some(widened) = widened else { break };
        if widened
            .iter()
            .zip(items)
            .all(|(w, i)| *w == i.resource)
        {
            break;
        }
        let label = if items.len() == 1 {
            widened[0].clone()
        } else {
            format!("all {} items, {words}", items.len())
        };
        out.push(WidthOption { width, label });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(
        reply_items: Vec<gait_core::proto::gait::log::v1::SandboxUnlockReplyItem>,
        persisted_grants: usize,
        warnings: Vec<String>,
    ) -> gait_ops::permission::UnlockOutcome {
        gait_ops::permission::UnlockOutcome {
            reply_items,
            persisted_grants,
            warnings,
        }
    }

    #[test]
    fn a_failed_global_save_does_not_print_the_saved_line() {
        // `unlock` turns a failed persist into a warning and returns Ok with
        // `persisted_grants == 0` — the prompt must print the warning and NOT
        // a "saved to gait.jsonc" line.
        let o = outcome(
            vec![gait_core::proto::gait::log::v1::SandboxUnlockReplyItem {
                id: "u1".into(),
                decision: gait_core::proto::gait::log::v1::Decision::Allow as i32,
                scope: gait_core::proto::gait::log::v1::Scope::Global as i32,
                resource: None,
            }],
            0,
            vec!["could not persist grant to config: boom".into()],
        );
        let lines = unlock_outcome_lines(&[item()], &o);
        assert_eq!(
            lines,
            vec!["[gait] unlock: could not persist grant to config: boom"]
        );
    }

    #[test]
    fn a_multi_item_pause_with_a_shell_item_offers_exact_only() {
        // One answer widens EVERY item, so a single non-path `(shell)` item
        // must collapse the ladder to exact-only — the same rule the ACP
        // dialog applies.
        let shell = SandboxUnlockItem {
            id: "u2".into(),
            tool_name: "shell".into(),
            resource: "(shell)".into(),
            dimension: "shell".into(),
            preview: None,
            config_key: None,
            config_value: None,
        };
        let opts = pause_width_options(&[item(), shell]);
        assert_eq!(opts.len(), 1, "got: {opts:?}");
        assert_eq!(opts[0].width, gait_ops::permission::Width::Exact);
        assert!(opts[0].label.contains("2 items"), "got: {:?}", opts[0].label);
        // And a two-path pause that CAN be widened keeps the ladder, with a
        // label that names the whole pause rather than the first path.
        let second = SandboxUnlockItem {
            id: "u2".into(),
            resource: "/srv/other.bin".into(),
            ..item()
        };
        let opts = pause_width_options(&[item(), second]);
        assert!(opts.len() >= 2, "got: {opts:?}");
        assert!(opts[1].label.contains("2 items"), "got: {:?}", opts[1].label);
    }

    #[test]
    fn the_saved_line_names_each_items_own_resource() {
        let b = SandboxUnlockItem {
            id: "u2".into(),
            resource: "/srv/other.bin".into(),
            config_key: Some("sandbox.readable".into()),
            config_value: Some("/srv/other.bin".into()),
            ..item()
        };
        let reply = |id: &str, res: Option<&str>| {
            gait_core::proto::gait::log::v1::SandboxUnlockReplyItem {
                id: id.into(),
                decision: gait_core::proto::gait::log::v1::Decision::Allow as i32,
                scope: gait_core::proto::gait::log::v1::Scope::Global as i32,
                resource: res.map(|r| r.into()),
            }
        };
        let o = outcome(
            vec![reply("u1", Some("/opt/data")), reply("u2", Some("/srv"))],
            2,
            vec![],
        );
        let lines = unlock_outcome_lines(&[item(), b], &o);
        assert_eq!(
            lines,
            vec![
                "saved to gait.jsonc: sandbox.writable += /opt/data",
                "saved to gait.jsonc: sandbox.readable += /srv",
            ]
        );
    }

    fn item() -> SandboxUnlockItem {
        SandboxUnlockItem {
            id: "u1".into(),
            tool_name: "write".into(),
            resource: "/opt/data/out.bin".into(),
            dimension: "write".into(),
            preview: None,
            config_key: Some("sandbox.writable".into()),
            config_value: Some("/opt/data/out.bin".into()),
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

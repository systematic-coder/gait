//! The model-visible text for a sandbox block: which rule blocked the command,
//! and that the user decides, not the agent. The agent cannot change the
//! sandbox config; the text says so and names the key the user would edit.

use crate::proto::gait::log::v1::SandboxUnlockItem;

/// The text appended to a shell result when the sandbox blocked it and the
/// block offered an unlock. A named block (with a config key) names the path,
/// the dimension and the key; an unnamed one asks the user without a key.
/// `supervised` is true when a pause for the user can happen, which is when the
/// once-per-run unlock is offered as well.
pub(crate) fn block_text(item: &SandboxUnlockItem, supervised: bool) -> String {
    match item.config_key.as_deref() {
        Some(key) => {
            let path = named_path(item);
            let run = if supervised {
                ", or unlock it for this run"
            } else {
                ""
            };
            format!(
                "sandbox blocked {dim} to {path}: not in {key}. To allow it, the user can add \"{path}\" to {key} in gait.jsonc{run}. Ask the user; you cannot change this config. After the user unlocks it, retry the command.",
                dim = item.dimension,
            )
        }
        None => UNNAMED.to_string(),
    }
}

/// One line for the REPL prompt: what was blocked, and the key it is not in.
#[allow(dead_code)] // the REPL prompt uses it (u4); no caller in this job yet
pub fn block_summary(item: &SandboxUnlockItem) -> String {
    match item.config_key.as_deref() {
        Some(key) => format!(
            "sandbox blocked {dim} to {path} (not in {key})",
            dim = item.dimension,
            path = named_path(item),
        ),
        None => "sandbox blocked this command (path not identified)".to_string(),
    }
}

/// The text for a policy denial: the existing `permission denied` wording,
/// with the fact that no unlock can lift it.
pub(crate) fn policy_denial_text(message: &str) -> String {
    format!("{message} This is not unlockable.")
}

const UNNAMED: &str = "sandbox blocked this command (path not identified). Ask the user whether to unlock it; you cannot change the sandbox config.";

/// The path the block names: the grant's value, falling back to the resource.
fn named_path(item: &SandboxUnlockItem) -> &str {
    item.config_value.as_deref().unwrap_or(&item.resource)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(key: &str, dimension: &str, path: &str) -> SandboxUnlockItem {
        SandboxUnlockItem {
            id: "t".into(),
            tool_name: "shell".into(),
            resource: path.into(),
            dimension: dimension.into(),
            preview: None,
            config_key: Some(key.into()),
            config_value: Some(path.into()),
                resources: vec![],
        }
    }

    #[test]
    fn a_write_block_text_names_the_path_the_key_and_says_ask_the_user() {
        let item = named("sandbox.writable", "write", "/opt/data");
        let text = block_text(&item, false);
        assert!(text.contains("write to /opt/data"), "{text}");
        assert!(text.contains("sandbox.writable"), "{text}");
        assert!(text.contains("Ask the user"), "{text}");
        assert!(text.contains("After the user unlocks it, retry"), "{text}");
        assert!(!text.contains("unlock it for this run"), "{text}");
        assert_eq!(
            block_summary(&item),
            "sandbox blocked write to /opt/data (not in sandbox.writable)"
        );
    }

    #[test]
    fn a_supervised_block_text_also_offers_the_run_unlock() {
        let item = named("sandbox.readable", "read", "/opt/data");
        assert!(block_text(&item, true).contains("or unlock it for this run"));
    }

    #[test]
    fn an_unnamed_block_text_asks_the_user_without_a_key() {
        let item = SandboxUnlockItem {
            id: "t".into(),
            tool_name: "shell".into(),
            resource: "(shell)".into(),
            dimension: "write".into(),
            preview: None,
            config_key: None,
            config_value: None,
                resources: vec![],
        };
        let text = block_text(&item, true);
        assert!(text.contains("Ask the user"), "{text}");
        assert!(
            !text.contains("sandbox."),
            "an unnamed block names no key: {text}"
        );
        assert_eq!(
            block_summary(&item),
            "sandbox blocked this command (path not identified)"
        );
    }

    #[test]
    fn a_policy_denial_text_says_not_unlockable() {
        let text =
            policy_denial_text("error: permission denied: `shell` matches deny pattern `rm *`");
        assert!(text.starts_with("error: permission denied:"), "{text}");
        assert!(text.ends_with("This is not unlockable."), "{text}");
    }
}

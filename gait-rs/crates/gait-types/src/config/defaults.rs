//! Single source of truth for every compiled-in default value.
//! `GaitConfig::default()`, the `gait init` scaffold, and the workflow-node
//! model resolution all derive from here so defaults can never drift.

use crate::config::{DenyConfig, NetworkConfig, PreviewPolicy, SandboxConfig};

pub fn default_allow() -> Vec<String> {
    ["read", "glob", "grep", "ls", "clarify", "inform"]
        .into_iter()
        .map(String::from)
        .collect()
}

pub fn default_deny() -> Vec<String> {
    Vec::new()
}

pub fn default_output_schema_retries() -> u8 {
    3
}

pub fn default_max_iter() -> Option<usize> {
    None
}

pub fn default_preview() -> PreviewPolicy {
    PreviewPolicy::OnAsk
}

pub fn default_show_thinking() -> bool {
    false
}

/// Validated built-in secrets denylist — read AND written by the `gait init`
/// scaffold as real, editable JSON, not hidden.
///
/// Every entry is a literal directory (or file) denied as a whole subtree; a
/// deny is an exact file or directory, never a pattern (see
/// `sandbox_deny_entry_problem`). One list for every OS: the same scaffold is
/// written everywhere, and an entry whose directory does not exist denies
/// nothing.
pub fn default_deny_paths() -> Vec<String> {
    [
        "~/.ssh",
        "~/.aws",
        "~/.config/gh",
        // macOS keychain — the user's login keychain database directory.
        "~/Library/Keychains",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

pub fn default_sandbox() -> SandboxConfig {
    SandboxConfig {
        on: true,
        readable: Vec::new(),
        writable: Vec::new(),
        network: NetworkConfig::Off,
        shell_whitelist: Vec::new(),
        tools: std::collections::HashMap::new(),
        deny: DenyConfig::default(),
        require: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_allow_is_read_only_set() {
        assert_eq!(
            default_allow(),
            vec!["read", "glob", "grep", "ls", "clarify", "inform"]
        );
    }

    #[test]
    fn default_sandbox_is_on_network_off() {
        let s = default_sandbox();
        assert!(s.on);
        assert!(s.writable.is_empty());
        assert!(matches!(s.network, crate::config::NetworkConfig::Off));
    }

    #[test]
    fn default_deny_paths_are_literal_credential_dirs() {
        assert_eq!(
            default_deny_paths(),
            vec![
                "~/.ssh",
                "~/.aws",
                "~/.config/gh",
                "~/Library/Keychains",
            ]
        );
    }

    #[test]
    fn default_deny_paths_all_pass_the_deny_entry_check() {
        for path in default_deny_paths() {
            for field in ["sandbox.deny.read", "sandbox.deny.write"] {
                assert_eq!(
                    crate::config::sandbox_deny_entry_problem(field, &path),
                    None,
                    "built-in deny {path:?} must survive the strict config check"
                );
            }
        }
    }
}

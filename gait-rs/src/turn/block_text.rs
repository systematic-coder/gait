//! The model-visible text for a policy denial: the existing `permission denied`
//! wording, with the fact that no unlock can lift it.

/// The text for a policy denial: the existing `permission denied` wording,
/// with the fact that no unlock can lift it.
pub(crate) fn policy_denial_text(message: &str) -> String {
    format!("{message} This is not unlockable.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_policy_denial_text_says_not_unlockable() {
        let text =
            policy_denial_text("error: permission denied: `shell` matches deny pattern `rm *`");
        assert!(text.starts_with("error: permission denied:"), "{text}");
        assert!(text.ends_with("This is not unlockable."), "{text}");
    }
}

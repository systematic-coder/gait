//! The path a shell sandbox block names, read from the command's output, and
//! the unlock target and config key that follow from it.
//!
//! Pure decisions the hand makes on the output it already scanned. Only the
//! shapes GNU coreutils and shells print are read: `<tool>: <path>: Permission
//! denied` and `<tool>: cannot <verb> '<path>': <reason>`. A block that names
//! no single path (a pipe, a wrapper, several candidates) is not claimed, and
//! the caller falls back to the unnamed block.

use std::path::{Path, PathBuf};

use super::denial_hint::{denial_dimension, FILESYSTEM_DENIAL_SIGNATURES};

/// The verbs that create or remove an entry: a grant on the entry itself
/// cannot cover them, only a grant on its parent directory can.
const CREATE_MARKERS: &[&str] = &[
    "cannot create",
    "cannot remove",
    "cannot mkdir",
    "cannot touch",
    "cannot rename",
    "cannot write",
];

/// What the shell output names for one sandbox block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NamedBlock {
    /// The denied path, made absolute against the call's cwd.
    pub(crate) path: PathBuf,
    /// `read` or `write`, from [`denial_dimension`]. Write when the text does
    /// not say, as that function does.
    pub(crate) dimension: &'static str,
    /// The line says the operation creates or removes the path.
    pub(crate) creates: bool,
}

/// The unlock to offer for a named block: the resource that gets granted, the
/// dimension, and the gait.jsonc key the user would add it to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnlockTarget {
    pub(crate) resource: PathBuf,
    pub(crate) dimension: &'static str,
    pub(crate) config_key: &'static str,
}

/// The one named path in the shell output, or `None` when the output names
/// none or more than one.
pub(crate) fn named_block(output: &str, cmd: &str, cwd: &Path) -> Option<NamedBlock> {
    let mut blocks: Vec<NamedBlock> = Vec::new();
    for line in output.lines() {
        let Some(sig) = FILESYSTEM_DENIAL_SIGNATURES
            .iter()
            .find(|sig| line.contains(*sig))
        else {
            continue;
        };
        let Some(raw) = path_before(line, sig) else {
            continue;
        };
        let path = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            cwd.join(raw)
        };
        let lower = line.to_lowercase();
        blocks.push(NamedBlock {
            path,
            dimension: denial_dimension(line, cmd),
            creates: CREATE_MARKERS.iter().any(|m| lower.contains(m)),
        });
    }
    let first = blocks.first()?.clone();
    blocks.iter().all(|b| b.path == first.path).then_some(first)
}

/// The path in a `<tool>: <path>: <reason>` or `<tool>: cannot <verb>
/// '<path>': <reason>` line, read from the text before the signature. The
/// tool prefix is required: without it the text is not a path claim.
fn path_before<'a>(line: &'a str, sig: &str) -> Option<&'a str> {
    let head = line[..line.find(sig)?].trim_end();
    let head = head.strip_suffix(':')?.trim_end();
    if let Some(quoted) = head.strip_suffix('\'') {
        let open = quoted.rfind('\'')?;
        let raw = &quoted[open + 1..];
        return (!raw.is_empty()).then_some(raw);
    }
    let (tool, raw) = head.rsplit_once(": ")?;
    let raw = raw.trim();
    (!tool.is_empty() && !raw.is_empty()).then_some(raw)
}

/// The path the grant must name for a block. A grant on a path that does not
/// exist is dropped by Landlock, and a file grant cannot create a file, so both
/// a create/remove and a missing path name the existing parent directory.
pub(crate) fn grant_resource(block: &NamedBlock) -> PathBuf {
    if block.creates || !block.path.exists() {
        if let Some(parent) = block.path.parent() {
            return parent.to_path_buf();
        }
    }
    block.path.clone()
}

/// The unlock to offer for a named block, or `None` when the grant already
/// covers the target: then the block is not the sandbox's to unlock. `granted`
/// answers whether the scope the hand ran with already covers a path for a
/// dimension.
pub(crate) fn unlock_target(
    block: &NamedBlock,
    granted: impl Fn(&Path, &str) -> bool,
) -> Option<UnlockTarget> {
    let resource = grant_resource(block);
    if granted(&resource, block.dimension) {
        return None;
    }
    let config_key = match block.dimension {
        "read" => "sandbox.readable",
        _ => "sandbox.writable",
    };
    Some(UnlockTarget {
        resource,
        dimension: block.dimension,
        config_key,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(output: &str, cmd: &str) -> Option<NamedBlock> {
        named_block(output, cmd, Path::new("/work"))
    }

    #[test]
    fn extracts_the_path_from_a_posix_permission_denied_line() {
        let b = block("cat: /etc/shadow: Permission denied\n", "cat /etc/shadow").unwrap();
        assert_eq!(b.path, PathBuf::from("/etc/shadow"));
        assert_eq!(b.dimension, "read");
        assert!(!b.creates);
    }

    #[test]
    fn extracts_the_path_from_a_cannot_create_line() {
        let b = block(
            "touch: cannot touch '/opt/x/new.txt': Permission denied\n",
            "touch /opt/x/new.txt",
        )
        .unwrap();
        assert_eq!(b.path, PathBuf::from("/opt/x/new.txt"));
        assert_eq!(b.dimension, "write");
        assert!(b.creates);
    }

    #[test]
    fn a_relative_path_is_made_absolute_against_the_call_cwd() {
        let b = named_block(
            "cat: notes/a.txt: Permission denied\n",
            "cat notes/a.txt",
            Path::new("/ws/repo/sub"),
        )
        .unwrap();
        assert_eq!(b.path, PathBuf::from("/ws/repo/sub/notes/a.txt"));
    }

    #[test]
    fn an_unparsable_block_keeps_the_shell_resource_with_no_config_key() {
        // No tool prefix and no path: nothing to name.
        assert!(block("Permission denied\n", "make install").is_none());
        // Two different paths: several candidates, none is named.
        assert!(block(
            "cat: /a/one: Permission denied\ncat: /a/two: Permission denied\n",
            "cat /a/one /a/two",
        )
        .is_none());
    }

    #[test]
    fn a_read_denial_gets_the_readable_key() {
        // An existing file is granted by its own path; only a create or a
        // missing path falls back to the parent.
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "x").unwrap();
        let line = format!("cat: {}: Permission denied\n", file.display());
        let b = named_block(&line, "cat a.txt", Path::new("/work")).unwrap();
        let target = unlock_target(&b, |_, _| false).unwrap();
        assert_eq!(target.config_key, "sandbox.readable");
        assert_eq!(target.dimension, "read");
        assert_eq!(target.resource, file);
    }

    #[test]
    fn a_create_names_the_existing_parent_directory() {
        let dir = tempfile::TempDir::new().unwrap();
        let missing = dir.path().join("new.txt");
        let line = format!(
            "touch: cannot touch '{}': Permission denied\n",
            missing.display()
        );
        let b = named_block(&line, "touch x", Path::new("/work")).unwrap();
        let target = unlock_target(&b, |_, _| false).unwrap();
        assert_eq!(target.resource, dir.path());
        assert_eq!(target.config_key, "sandbox.writable");
    }

    #[test]
    fn a_permission_denied_inside_the_scope_offers_no_unlock() {
        let b = block("cat: /ws/repo/a: Permission denied\n", "cat /ws/repo/a").unwrap();
        assert!(unlock_target(&b, |p, d| d == "read" && p.starts_with("/ws/repo")).is_none());
        assert!(unlock_target(&b, |_, _| false).is_some());
    }
}

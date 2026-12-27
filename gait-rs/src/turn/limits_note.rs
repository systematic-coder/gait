//! Model-facing note that states what a failed sealed shell command could
//! and could not do. It says what the sandbox limited, never that the
//! sandbox caused the failure.

use crate::proto::gait::log::v1 as pb;

/// The limits note for one replayed `SandboxApplied` event.
pub(super) fn limits_note(applied: &pb::SandboxApplied) -> String {
    let writable = if applied.writable_paths.is_empty() {
        "nothing".to_string()
    } else {
        applied.writable_paths.join(", ")
    };
    let readable = if applied.read_all {
        "everything".to_string()
    } else if applied.readable_paths.is_empty() {
        "the above".to_string()
    } else {
        format!("the above, plus {}", applied.readable_paths.join(", "))
    };

    let mut lines = vec![
        "[sandbox] This command ran in a sandbox.".to_string(),
        format!("  can write: {writable}"),
        format!("  can read:  {readable}"),
    ];
    if !applied.read_deny_paths.is_empty() {
        lines.push(format!(
            "  cannot read or write: {}",
            applied.read_deny_paths.join(", ")
        ));
    }
    if !applied.write_deny_paths.is_empty() {
        lines.push(format!(
            "  cannot write: {} (unless listed above)",
            applied.write_deny_paths.join(", ")
        ));
    }
    lines.push(format!("  network:   {}", network_text(applied.network)));
    lines.push(format!("  local ports: {}", listen_text(applied.listen)));
    if applied.deny_ancestors_list_only {
        lines.push(
            "  also: nothing directly in a folder that leads to a blocked path can be made, removed or renamed"
                .to_string(),
        );
    }
    lines
        .push("The command failed. Gait can't tell whether the sandbox was the cause.".to_string());
    lines.join("\n")
}

fn network_text(network: i32) -> &'static str {
    match pb::SandboxNetwork::try_from(network) {
        Ok(pb::SandboxNetwork::Off) => "off",
        Ok(pb::SandboxNetwork::TcpOff) => {
            "outgoing TCP blocked (UDP and unix sockets are not limited)"
        }
        Ok(pb::SandboxNetwork::WebPorts) => {
            "outgoing TCP to ports 80 and 443 only (hosts are not limited)"
        }
        Ok(pb::SandboxNetwork::On) => "on",
        _ => "not recorded",
    }
}

fn listen_text(listen: i32) -> &'static str {
    match pb::SandboxListen::try_from(listen) {
        Ok(pb::SandboxListen::Any) => "can listen",
        Ok(pb::SandboxListen::Loopback) => "can listen on localhost only",
        Ok(pb::SandboxListen::NoTcp) => "cannot listen on TCP ports",
        Ok(pb::SandboxListen::None) => "cannot listen",
        _ => "not recorded",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_note_lists_write_read_and_network_and_says_it_cannot_tell() {
        let applied = pb::SandboxApplied {
            enforcement: pb::SandboxEnforcement::Active as i32,
            writable_paths: vec!["A".into(), "B".into()],
            readable_paths: vec!["C".into(), "D".into()],
            read_deny_paths: vec!["E".into()],
            write_deny_paths: vec!["F".into()],
            network: pb::SandboxNetwork::Off as i32,
            listen: pb::SandboxListen::None as i32,
            ..Default::default()
        };
        let note = limits_note(&applied);
        let expected = "\
[sandbox] This command ran in a sandbox.
  can write: A, B
  can read:  the above, plus C, D
  cannot read or write: E
  cannot write: F (unless listed above)
  network:   off
  local ports: cannot listen
The command failed. Gait can't tell whether the sandbox was the cause.";
        assert_eq!(note, expected);
    }

    #[test]
    fn the_note_says_nothing_writable_everything_readable_and_the_also_line() {
        let applied = pb::SandboxApplied {
            enforcement: pb::SandboxEnforcement::Active as i32,
            read_all: true,
            network: pb::SandboxNetwork::WebPorts as i32,
            listen: pb::SandboxListen::Loopback as i32,
            deny_ancestors_list_only: true,
            ..Default::default()
        };
        let note = limits_note(&applied);
        let expected = "\
[sandbox] This command ran in a sandbox.
  can write: nothing
  can read:  everything
  network:   outgoing TCP to ports 80 and 443 only (hosts are not limited)
  local ports: can listen on localhost only
  also: nothing directly in a folder that leads to a blocked path can be made, removed or renamed
The command failed. Gait can't tell whether the sandbox was the cause.";
        assert_eq!(note, expected);
    }
}

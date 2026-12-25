//! Model-facing text of a verified incoming message.
//!
//! The log keeps the structured fields of an attested `Message`
//! (`IncomingMessage`), not rendered text. Fold re-renders them here with the
//! renderer version recorded on each message, so a format change cannot
//! silently rewrite how old sessions replay. Rendering is delegated to
//! `message_attestation::render_message`, the one renderer shared with
//! structmuxd, which escapes every attribute and the body.
use std::sync::OnceLock;

use gait_proto::gait::log::v1::{Event, IncomingMessage};
use identity_crypto::pb;
use identity_crypto::PrincipalId;
use message_attestation::{render_message, MessageView, RenderOptions, Trust};

/// The agent id this process runs as, for `to="you"` and `mentions-you`.
/// Installed once by the entry point that owns the identity; a second install
/// is ignored. Without one, no target or mention renders as "you".
static PROCESS_SELF_ID: OnceLock<String> = OnceLock::new();

pub fn install_process_self_id(id: impl Into<String>) {
    let _ = PROCESS_SELF_ID.set(id.into());
}

/// The closing line `message_attestation`'s list form holds once after the
/// last message of a list in which some message needs no reply. gait renders
/// one event at a time, so the fold holds it on the LAST message of a run of
/// consecutive incoming messages instead (see [`advance_run_line`]).
pub(crate) const NO_REPLY_LINE: &str = message_attestation::NO_REPLY_LINE;

/// Fold one incoming message into the closing-line state of its run. `prev`
/// is the previous message's text when this message continues a run (the last
/// message pushed one after another, `deferred.last()` during a tool-call
/// run), `None` when it starts one. Returns whether the message being pushed
/// must carry the line: when some message of the run needs no reply, the
/// run's LAST message ends with it — the line is moved forward off the
/// previous message as the next one arrives.
pub(crate) fn advance_run_line(prev: Option<&mut String>, current_needs_no_reply: bool) -> bool {
    match prev {
        Some(text) => {
            let suffix = format!("\n{NO_REPLY_LINE}");
            let had = text.ends_with(&suffix);
            if had {
                text.truncate(text.len() - suffix.len());
            }
            had || current_needs_no_reply
        }
        None => current_needs_no_reply,
    }
}

/// True when the message carries the structured fields of a verified Message.
pub(crate) fn is_structured(m: &IncomingMessage) -> bool {
    !m.message_id.is_empty()
}

/// The rendered text of a structured, non-rejected incoming message, plus
/// whether the message "needs no reply" from this agent — `render_version >= 3`
/// and `reply_required` false, the condition under which the run it belongs to
/// ends with `message_attestation::NO_REPLY_LINE`. `None` when the message
/// cannot be rendered (no verified author on the event, or the stored fields no
/// longer pass the Message rules). A message that cannot be rendered is left
/// out of the model's context rather than shown unlabeled.
pub(crate) fn rendered_with_reply(ev: &Event, m: &IncomingMessage) -> Option<(String, bool)> {
    if m.rejected_provenance_claim || !is_structured(m) {
        return None;
    }
    let Some(author) = ev.provenance.iter().find_map(|p| p.author_id.as_deref()) else {
        record_unrendered(&m.message_id, NoVerifiedAuthor);
        return None;
    };
    let view = MessageView {
        message_id: &m.message_id,
        author_id: author,
        to: &m.to,
        via: &m.via,
        reply_to: m.reply_to.as_deref(),
        references: &m.references,
        mentions: &m.mentions,
        reply: pb::ReplyExpected::try_from(m.reply).unwrap_or(pb::ReplyExpected::Unspecified),
        author_name: m.from_name.as_deref(),
        body: &m.content,
    };
    // The owner was logged as a string; one that no longer parses as a
    // canonical id is dropped, so it can only withhold the marker.
    let owner = m
        .owner_id
        .as_deref()
        .and_then(|id| PrincipalId::parse_canonical(id).ok());
    let options = RenderOptions {
        owner: owner.as_ref(),
    };
    let self_id = PROCESS_SELF_ID.get().map(String::as_str).unwrap_or("");
    match render_message(&view, self_id, Trust::Verified, m.render_version, &options) {
        Ok(text) => {
            let needs_no_reply =
                m.render_version >= 3 && !message_attestation::reply_required(&view, self_id);
            Some((text, needs_no_reply))
        }
        Err(error) => {
            // A delivery that does not verify never reaches the model: a security
            // signal, so it is a coded record and not a line on stderr.
            record_unrendered(&m.message_id, error);
            None
        }
    }
}

/// Why a logged incoming message was left out of the model's context.
#[derive(Debug, thiserror::Error, coded_error::CodedError)]
#[coded(namespace = "gait.retrace")]
pub enum UnrenderedMessage {
    #[error("incoming message {message_id} was not rendered into context: {source}")]
    #[coded(code = "incoming_not_rendered", class = Logical)]
    NotRendered {
        message_id: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

/// The logged event names no verified author.
#[derive(Debug, thiserror::Error)]
#[error("the event carries no verified author")]
struct NoVerifiedAuthor;

fn record_unrendered(message_id: &str, source: impl std::error::Error + Send + Sync + 'static) {
    let error = UnrenderedMessage::NotRendered {
        message_id: message_id.to_owned(),
        source: Box::new(source),
    };
    #[cfg(feature = "telemetry")]
    {
        let error = coded_error::into_anyhow(error);
        concord_telemetry::error_anyhow!(&error, source = "gait.retrace", message_id = %message_id);
    }
    #[cfg(not(feature = "telemetry"))]
    crate::err_line!("[gait] {error}");
}

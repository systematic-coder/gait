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
use identity_crypto::PrincipalId;
use message_attestation::{render_message, MessageView, RenderOptions, Trust};

/// The agent id this process runs as, for `to="you"` and `mentions-you`.
/// Installed once by the entry point that owns the identity; a second install
/// is ignored. Without one, no target or mention renders as "you".
static PROCESS_SELF_ID: OnceLock<String> = OnceLock::new();

pub fn install_process_self_id(id: impl Into<String>) {
    let _ = PROCESS_SELF_ID.set(id.into());
}

/// True when the message carries the structured fields of a verified Message.
pub(crate) fn is_structured(m: &IncomingMessage) -> bool {
    !m.message_id.is_empty()
}

/// The rendered text of a structured, non-rejected incoming message, or `None`
/// when the message cannot be rendered (no verified author on the event, or the
/// stored fields no longer pass the Message rules). A message that cannot be
/// rendered is left out of the model's context rather than shown unlabeled.
pub(crate) fn rendered(ev: &Event, m: &IncomingMessage) -> Option<String> {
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
        Ok(text) => Some(text),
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

//! `install_self_identity` must also install the retrace renderer's self id:
//! the brain folds the model's text with `--self-id` and no gait-acp parent,
//! so without this no delivery would ever say a reply is required.

use gait_proto::gait::log::v1 as pb;
use identity_crypto::pb as ic;

#[test]
fn an_installed_self_identity_makes_a_needed_reply_render_the_sentence() {
    // A fresh principal every process run: `install_process_self_id` is a
    // process-wide OnceLock, and no other test in this program installs one.
    let duo = identity_crypto::jwk_duo::GenerationService::generate_key_duo();
    let self_id = identity_crypto::principal_id(&duo).to_string();
    gait_core::install_self_identity(gait_core::SelfIdentity {
        agent_id: self_id.clone(),
        name: None,
        reply_instructions: None,
    });

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tx.jsonl");
    let author_duo = identity_crypto::jwk_duo::GenerationService::generate_key_duo();
    let author = identity_crypto::principal_id(&author_duo).to_string();
    gait_proto::wire::append_with_given_provenances(
        &path,
        gait_proto::wire::body(pb::payload::Kind::IncomingMessage(pb::IncomingMessage {
            content: "hello".into(),
            message_id: "m-1".into(),
            to: vec![ic::Target {
                target: Some(ic::target::Target::RecipientId(self_id.clone())),
            }],
            via: vec![ic::Target {
                target: Some(ic::target::Target::RecipientId(self_id.clone())),
            }],
            render_version: message_attestation::RENDER_VERSION,
            reply: ic::ReplyExpected::Needed as i32,
            ..Default::default()
        })),
        vec![pb::Provenance {
            author_id: Some(author.clone()),
            ..Default::default()
        }],
        gait_proto::envelope::EventScope::Session,
    )
    .unwrap();

    let msgs = gait_core::session::messages_from_path(&path).unwrap();
    assert_eq!(msgs.len(), 1);
    let text = match &msgs[0] {
        gait_core::types::Message::User {
            content: gait_core::types::MessageContent::Text(t),
            ..
        } => t.clone(),
        other => panic!("expected a user message, got {other:?}"),
    };
    assert!(
        text.ends_with("A reply to m-1 is required, with that id as reply_to."),
        "the installed self id must make the delivery say a reply is required: {text}"
    );
}

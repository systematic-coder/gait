//! ACP-edge verification of `Delivery`s of author-signed `Message`s (messages
//! and ids design) and conversion into Gait's generic verified
//! incoming-message representation. This protocol-specific code lives at the
//! ACP integration boundary; shared log folding only sees the structured
//! fields it logs.
//!
//! [`VerifiedIncoming`] carries the whole verified `Message` (id, targets,
//! thread, mentions, body) and the `via` targets alongside its author. The
//! body lives inside the author's signed transcript, so a valid signature
//! proves it was not substituted, but only for whoever reads it FROM the
//! verified list this module returns. The handler must build both the logged
//! event body and the model-facing rendering exclusively from that list.
//!
//! Verification and confirmation are split. [`Attestor::verify`] checks the
//! signature, the deliverer's trust, the recipient and the sequence against
//! the replay store but records nothing. The returned [`VerifiedBatch`]
//! carries the obligation to confirm: its [`VerifiedBatch::into_parts`] hands
//! back an `OnDurable` closure that the turn source runs once the batch is in
//! the log. Until then the `(deliverer, sequence)` pair is claimed in a
//! process-wide in-flight set, so a second session delivering the same batch
//! is rejected like a replay. A Message whose `(author, message_id)` was
//! already delivered is dropped from the batch even inside a fresh Delivery.
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Result, anyhow, bail};
use gait_core::port::input::OnDurable;
use identity_crypto::{PrincipalId, PublicKey, now_unix, pb};
use message_attestation::{
    AttestationError, DEFAULT_META_KEY, DeliveryPolicy, PendingSequence, ReplayStore, confirm,
    verify_delivery_meta,
};

use crate::delivery_state::DeliveryState;
use crate::error::{AttestationStateError, PromptError};

/// One verified message from a delivery: the authoritative `Message`, the
/// targets that caused this recipient to get it, and its verified author.
/// The message body is the ONLY body a caller may use for this message.
pub struct VerifiedIncoming {
    pub author_id: String,
    pub message: pb::Message,
    pub via: Vec<pb::Target>,
    /// The author's registered name, as signed into the Delivery.
    pub author_name: Option<String>,
}

/// The `_meta` key under which the process hands over its owner principal.
/// It sits beside the Delivery, outside the signed bytes: a local fact at the
/// same trust as everything else the process passes in.
pub const OWNER_META_KEY: &str = "structmux/owner";

/// The owner principal in a prompt's `_meta`, kept only when it parses as a
/// canonical principal id. Anything else is ignored: a bad value can only
/// withhold the `owner` marker, never grant it.
pub fn owner_from_meta(
    meta: &Option<serde_json::Map<String, serde_json::Value>>,
) -> Option<String> {
    let raw = meta.as_ref()?.get(OWNER_META_KEY)?.as_str()?;
    PrincipalId::parse_canonical(raw)
        .ok()
        .map(|id| id.to_string())
}

/// Process-wide attestation state for the agent this process runs as. The
/// own-device set is NOT cached: each [`Attestor::verify`] reloads the agent
/// keys, so a device renewed or rotated after startup is recognised.
pub struct Attestor {
    identity_dir: PathBuf,
    self_id: PrincipalId,
    trusted: Vec<PrincipalId>,
    state: Arc<DeliveryState>,
    in_flight: Arc<Mutex<HashSet<(String, u64)>>>,
}

/// A verified batch: its messages, and the confirmation to run once durable.
pub struct VerifiedBatch {
    pub messages: Vec<VerifiedIncoming>,
    delivery_id: String,
    deliverer: String,
    confirmation: Confirmation,
}

struct Confirmation {
    pending: PendingSequence,
    state: Arc<DeliveryState>,
    seen: Vec<(String, String)>,
    claim: InFlight,
}

/// A `(deliverer, sequence)` claimed by one verified batch. Released on drop,
/// so an abandoned batch (its append failed, its turn never started) frees the
/// sequence for a retry.
struct InFlight {
    set: Arc<Mutex<HashSet<(String, u64)>>>,
    key: (String, u64),
}

impl Drop for InFlight {
    fn drop(&mut self) {
        lock(&self.set).remove(&self.key);
    }
}

fn lock(set: &Mutex<HashSet<(String, u64)>>) -> MutexGuard<'_, HashSet<(String, u64)>> {
    set.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Attestor {
    /// Opens the attestation state for the agent in `identity_dir`, keeping its
    /// replay and dedupe state under `state_dir`, and checking at startup that
    /// the agent has a device to accept deliveries for.
    pub fn open(identity_dir: &Path, state_dir: &Path, trusted: Vec<PrincipalId>) -> Result<Self> {
        let public = gait_identity::load_keys(identity_dir)?.public();
        ensure_own_devices(identity_dir, &public.device_keys_at(now_unix()))?;
        let self_id = public.principal_id.clone();
        let state = DeliveryState::open(state_dir, &self_id.to_string())?;
        Ok(Self {
            identity_dir: identity_dir.to_owned(),
            self_id,
            trusted,
            state: Arc::new(state),
            in_flight: Arc::new(Mutex::new(HashSet::new())),
        })
    }

    /// The id this process runs as; also the replay scope.
    pub fn self_id(&self) -> &PrincipalId {
        &self.self_id
    }

    /// Verifies the delivery in a prompt's `_meta` object. `Ok(None)` when
    /// there is none. Any rejection is an error, and records nothing. The own
    /// devices are read from the identity directory now, as of the system clock.
    pub fn verify(
        &self,
        meta: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<Option<VerifiedBatch>> {
        self.verify_with_gap(meta, || {})
    }

    /// [`Attestor::verify`] with a hook that runs between reading the replay
    /// store and claiming the sequence, so a test can interleave another
    /// session's confirmation exactly there.
    fn verify_with_gap(
        &self,
        meta: &serde_json::Map<String, serde_json::Value>,
        between_read_and_claim: impl FnOnce(),
    ) -> Result<Option<VerifiedBatch>> {
        let now = now_unix();
        let own_devices = gait_identity::load_keys(&self.identity_dir)?
            .public()
            .device_keys_at(now);
        ensure_own_devices(&self.identity_dir, &own_devices)?;
        let policy = DeliveryPolicy {
            trusted: &self.trusted,
            self_id: &self.self_id,
            own_devices: &own_devices,
            max_age_secs: None,
            now_unix: now,
        };
        let replay = self.state.replay();
        let meta = serde_json::Value::Object(meta.clone());
        let Some(verified) =
            verify_delivery_meta(&meta, DEFAULT_META_KEY, &policy, replay.as_ref())?
        else {
            return Ok(None);
        };
        let (delivery, pending) = (verified.delivery, verified.pending);
        between_read_and_claim();
        let deliverer = delivery.deliverer().to_string();
        let sequence = delivery.sequence();
        let claim = self.claim(&deliverer, sequence)?;
        // Another session may have confirmed this sequence (and dropped its claim)
        // after the replay read above and before our claim. Re-read under the
        // claim: from here on no other session can confirm it concurrently.
        if let Some(last) = replay
            .last_seen(&self.self_id.to_string(), &deliverer)
            .map_err(|error| store_failure(&self.state.replay_path(), error))?
            && sequence <= last
        {
            bail!(
                "attested batch {deliverer}#{sequence} was already confirmed (last {last}); replay rejected"
            );
        }
        let mut seen = Vec::new();
        let mut messages = Vec::new();
        for message in delivery.messages() {
            let key = message.key();
            let key = (key.author.to_string(), key.message_id);
            seen.push(key.clone());
            if self.state.seen(&key.0, &key.1) {
                continue;
            }
            messages.push(VerifiedIncoming {
                author_id: message.author().to_string(),
                message: message.message().clone(),
                via: message.via().to_vec(),
                author_name: message.author_name().map(|name| name.as_str().to_owned()),
            });
        }
        Ok(Some(VerifiedBatch {
            messages,
            delivery_id: delivery.delivery_id().to_string(),
            deliverer,
            confirmation: Confirmation {
                pending,
                state: self.state.clone(),
                seen,
                claim,
            },
        }))
    }

    fn claim(&self, deliverer: &str, sequence: u64) -> Result<InFlight> {
        let key = (deliverer.to_owned(), sequence);
        if !lock(&self.in_flight).insert(key.clone()) {
            bail!("attested batch {deliverer}#{sequence} is already in flight (possible replay)");
        }
        Ok(InFlight {
            set: self.in_flight.clone(),
            key,
        })
    }
}

fn ensure_own_devices(identity_dir: &Path, own_devices: &[PublicKey]) -> Result<()> {
    if own_devices.is_empty() {
        bail!(
            "the agent at {} has no device signing key to accept deliveries for",
            identity_dir.display()
        );
    }
    Ok(())
}

impl VerifiedBatch {
    /// Ids of every message the delivery carried, including those already seen
    /// and dropped from `messages`.
    /// The delivery's id (stable across resends) and who delivered it.
    pub fn delivery(&self) -> (&str, &str) {
        (&self.delivery_id, &self.deliverer)
    }

    pub fn delivered_ids(&self) -> Vec<String> {
        self.confirmation
            .seen
            .iter()
            .map(|(_, id)| id.clone())
            .collect()
    }

    /// Splits the batch into its messages and the closure that confirms it.
    /// The turn source runs the closure right after the batch's events are
    /// appended. If the append fails the closure is dropped unrun, and dropping
    /// it releases the in-flight claim without advancing the replay store.
    /// `messages` is empty when every message was already delivered; the
    /// caller still runs the closure so the sequence advances.
    pub fn into_parts(self) -> (Vec<VerifiedIncoming>, OnDurable) {
        let Confirmation {
            pending,
            state,
            seen,
            claim,
        } = self.confirmation;
        let on_durable: OnDurable = Box::new(move || {
            let _claim = claim;
            match confirm(state.replay().as_ref(), pending) {
                Ok(()) => {}
                Err(AttestationError::Replay { last, got, .. }) => {
                    // Already confirmed and logged: the turn goes on, and the record
                    // says it happened.
                    let error = coded_error::into_anyhow(
                        crate::error::PromptError::AttestationReplayConfirmed { last, got },
                    );
                    concord_telemetry::error_anyhow!(&error, source = "gait-acp.attestation");
                }
                Err(error @ AttestationError::Store(_)) => {
                    return Err(coded_error::into_anyhow(AttestationStateError::from_store(
                        state.replay_path().as_path(),
                        &error,
                    )));
                }
                Err(error) => return Err(anyhow!("confirm attested batch: {error}")),
            }
            state.mark_seen(&seen)
        });
        (self.messages, on_durable)
    }
}

/// Verifies the delivery (if any) in a prompt's `_meta`. Without an agent
/// identity there is no own-device list to verify against, so a delivery
/// that is present is an error.
pub fn verify_prompt(
    attestor: Option<&Attestor>,
    meta: &Option<serde_json::Map<String, serde_json::Value>>,
) -> Result<Option<VerifiedBatch>> {
    let Some(meta) = meta else {
        return Ok(None);
    };
    if !meta.contains_key(DEFAULT_META_KEY) {
        return Ok(None);
    }
    let attestor = attestor
        .ok_or_else(|| coded_error::into_anyhow(PromptError::AttestationMissingOwnDevices))?;
    attestor
        .verify(meta)
        .map_err(|error| map_attestation_error(error, &attestor.state.replay_path()))
}

/// Types a library failure met while verifying a delivery. A store failure
/// becomes the coded attestation-state error naming `replay_path`; anything not
/// listed passes through unchanged.
fn map_attestation_error(error: anyhow::Error, replay_path: &Path) -> anyhow::Error {
    let typed = match coded_error::downcast_ref::<AttestationError>(&error) {
        Some(AttestationError::UnknownDeliverer(who)) => {
            PromptError::AttestationUnknownDeliverer(who.clone())
        }
        // One code for every signature failure, with the library's own text as
        // the detail so the record says which check failed. The text also
        // reaches the peer (a logical error keeps its message); it describes
        // the peer's own delivery and holds nothing local.
        Some(
            failure @ (AttestationError::BadSignature
            | AttestationError::DelivererDevice(_)
            | AttestationError::MessageSignature { .. }
            | AttestationError::WrongBodyType { .. }),
        ) => PromptError::AttestationBadSignature(failure.to_string()),
        Some(AttestationError::NotARecipient) => PromptError::AttestationNotRecipient,
        Some(AttestationError::WrongRecipient) => PromptError::AttestationRecipientIdMismatch,
        Some(AttestationError::WrongAudience { index }) => {
            PromptError::AttestationAudienceMismatch { index: *index }
        }
        Some(
            AttestationError::InvalidMessage { .. }
            | AttestationError::InvalidDeliveryId
            | AttestationError::InvalidVia { .. },
        ) => PromptError::AttestationInvalidMessage(
            coded_error::downcast_ref::<AttestationError>(&error)
                .map(|e| e.to_string())
                .unwrap_or_default(),
        ),
        Some(AttestationError::Stale { age, max }) => {
            PromptError::AttestationStale(format!("age {age}s, max {max}s"))
        }
        Some(AttestationError::Replay {
            principal,
            last,
            got,
        }) => PromptError::AttestationReplay(format!(
            "replay for {principal}: last {last}, got {got}"
        )),
        Some(AttestationError::EmptyMessages | AttestationError::NoRecipients) => {
            PromptError::AttestationEmpty
        }
        Some(AttestationError::OwnDevicesMissing) => PromptError::AttestationMissingOwnDevices,
        Some(AttestationError::TooManyMessages { count, max }) => PromptError::TooManyMessages {
            count: *count,
            max: *max,
        },
        Some(AttestationError::InvalidRecipientDevice { index }) => {
            PromptError::InvalidRecipientDevice { index: *index }
        }
        Some(AttestationError::InvalidName { reason }) => {
            PromptError::InvalidName((*reason).to_owned())
        }
        Some(AttestationError::StrayName { principal }) => {
            PromptError::StrayName(principal.clone())
        }
        Some(AttestationError::SessionExpired { not_after, now }) => PromptError::SessionExpired {
            not_after: *not_after,
            now: *now,
        },
        Some(AttestationError::Randomness(source)) => PromptError::Randomness(source.to_string()),
        Some(store @ AttestationError::Store(_)) => {
            return coded_error::into_anyhow(AttestationStateError::from_store(replay_path, store));
        }
        _ => return error,
    };
    coded_error::into_anyhow(typed)
}

/// A replay-store failure outside `verify_prompt`'s match, coded.
fn store_failure(replay_path: &Path, error: AttestationError) -> anyhow::Error {
    coded_error::into_anyhow(AttestationStateError::from_store(replay_path, &error))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(error: &anyhow::Error) -> &'static str {
        coded_error::facts_anyhow(error).code
    }

    fn mapped(error: AttestationError) -> anyhow::Error {
        map_attestation_error(
            coded_error::into_anyhow(error),
            Path::new("/state/attestation/p256:aa/replay.json"),
        )
    }

    #[test]
    fn a_signature_failure_keeps_the_library_text_as_detail() {
        let error = mapped(AttestationError::BadSignature);
        assert_eq!(code(&error), "gait.acp.prompt.attestation_bad_signature");
        assert!(
            error
                .to_string()
                .contains(&AttestationError::BadSignature.to_string()),
            "{error}"
        );
    }

    #[test]
    fn attestation_errors_map_to_coded_prompt_errors() {
        let boxed = || -> Box<dyn std::error::Error + Send + Sync> { "boom".into() };
        let table: Vec<(AttestationError, &str)> = vec![
            (
                AttestationError::TooManyMessages { count: 9, max: 8 },
                "too_many_messages",
            ),
            (
                AttestationError::InvalidRecipientDevice { index: 1 },
                "invalid_recipient_device",
            ),
            (
                AttestationError::InvalidName { reason: "empty" },
                "invalid_name",
            ),
            (
                AttestationError::StrayName {
                    principal: "p256:aa".into(),
                },
                "stray_name",
            ),
            (
                AttestationError::SessionExpired {
                    not_after: 1,
                    now: 2,
                },
                "session_expired",
            ),
            (AttestationError::Randomness(boxed()), "randomness"),
        ];
        for (error, want) in table {
            let got = code(&mapped(error));
            assert_eq!(got, format!("gait.acp.prompt.{want}"));
        }
    }

    #[test]
    fn a_store_error_maps_to_the_coded_attestation_state_error() {
        let error = mapped(AttestationError::Store(Box::new(
            identity_keyfile::KeyfileError::InsecureDir("/state/attestation/p256:aa".into()),
        )));
        assert_eq!(code(&error), "gait.acp.attestation_state.insecure");
        let text = format!("{error:#}");
        assert!(text.contains("/state/attestation/p256:aa"), "{text}");
        assert!(text.contains("tighten the permissions (chmod 700 for a directory, chmod 600 for a file) and retry"), "{text}");
    }

    #[test]
    fn unmapped_attestation_errors_pass_through() {
        let error = mapped(AttestationError::NotObject);
        assert_eq!(code(&error), "message.attestation.not_object");
    }
}

//! A delivered offline kit, from the control message to the answer (design 5.7.2; ADR-593,
//! ADR-594, ADR-612).
//!
//! [`Receiver`] opens the kit ([`super::open`]), checks its offline token, refuses an expired
//! kit, has a [`KitFetcher`] fetch and cache the documents, judges the kit ([`super::judge`]) and
//! only then keeps it ([`KitStore::keep`]). The first step that fails decides the answer, and a
//! refused kit leaves the held one as it was.

use std::pin::Pin;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use shared_crypto::{PublicKey, offline_token as token_envelope};
use shared_proto::{InstructionRejectReason, OfflineKit, OfflineKitOutcome, OfflineToken};

use super::store::{KeepError, KitStore};
use super::{KitDocuments, KitRefusal, VerifiedKit, judge, open};
use crate::identification::PlanSource;

/// An `offlineKit` message: the kit ID it names and the two envelopes in base64, each `None`
/// when the message had no string for it.
#[derive(Debug)]
pub struct KitOffer {
    pub kit_id: String,
    pub kit: Option<String>,
    pub offline_token: Option<String>,
}

/// What [`OfflineKits::offer`] returns.
pub type Answering<'a> = Pin<Box<dyn Future<Output = OfflineKitOutcome> + Send + 'a>>;

/// Where the control channel hands an offered kit.
pub trait OfflineKits: Send + Sync {
    /// Takes the kit or refuses it. The control channel calls it for one offer at a time, and
    /// drops the future when the connection ends.
    fn offer(&self, offer: KitOffer) -> Answering<'_>;
}

/// An agent with no way to fetch a kit's documents: every offer is refused, unread.
#[derive(Debug)]
pub struct NoOfflineKits;

impl OfflineKits for NoOfflineKits {
    fn offer(&self, _offer: KitOffer) -> Answering<'_> {
        tracing::warn!("offline kit refused: this agent has no source of its documents");
        Box::pin(std::future::ready(OfflineKitOutcome::DocumentUnavailable))
    }
}

/// The fetched documents and plan of a kit, by hash.
pub trait KitSources: KitDocuments + PlanSource + Send {}

impl<T: KitDocuments + PlanSource + Send> KitSources for T {}

/// Why a kit's documents could not all be fetched. The cause's text is logged, so it names no
/// digest.
#[derive(Debug, thiserror::Error)]
#[error("the offline kit's documents cannot be fetched")]
pub struct KitFetchError(#[source] pub Box<dyn std::error::Error + Send + Sync>);

/// What [`KitFetcher::fetch`] returns.
pub type Fetching<'a> =
    Pin<Box<dyn Future<Output = Result<Box<dyn KitSources>, KitFetchError>> + Send + 'a>>;

/// Fetches what a kit needs: the documents of its hashes, its plan and the documents the plan
/// names.
pub trait KitFetcher: Send + Sync {
    /// Returns only once everything is fetched and cached.
    fn fetch<'a>(&'a self, kit: &'a OfflineKit) -> Fetching<'a>;
}

/// The handling of offered kits for one registered agent.
pub struct Receiver {
    /// The server's instruction key, which signs kits and offline tokens.
    pub trusted_key: PublicKey,
    pub agent_id: String,
    /// The registration record's owner and preset.
    pub owner_id: String,
    pub preset: String,
    pub store: Arc<KitStore>,
    pub fetcher: Arc<dyn KitFetcher>,
}

impl std::fmt::Debug for Receiver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Receiver").finish_non_exhaustive()
    }
}

impl OfflineKits for Receiver {
    fn offer(&self, offer: KitOffer) -> Answering<'_> {
        Box::pin(async move {
            match self.receive(offer).await {
                Ok(()) => OfflineKitOutcome::Accepted,
                Err(refused) => refused,
            }
        })
    }
}

impl Receiver {
    async fn receive(&self, offer: KitOffer) -> Result<(), OfflineKitOutcome> {
        let kit = self.open_offer(&offer)?;
        let store = Arc::clone(&self.store);
        let (kit, expired) = blocking(move || {
            let expired = store.expired_on_arrival(&kit);
            (kit, expired)
        })
        .await?;
        if expired.map_err(|_logged_by_the_store| OfflineKitOutcome::StoreFailed)? {
            log_refused(&offer.kit_id, OfflineKitOutcome::Expired, None);
            return Err(OfflineKitOutcome::Expired);
        }
        let sources = self.fetcher.fetch(kit.kit()).await.map_err(|error| {
            let outcome = OfflineKitOutcome::DocumentUnavailable;
            log_refused(&offer.kit_id, outcome, Some(&error.0.to_string()));
            outcome
        })?;
        let store = Arc::clone(&self.store);
        let (owner_id, preset) = (self.owner_id.clone(), self.preset.clone());
        blocking(move || {
            judge(&kit, &preset, &owner_id, &*sources, &*sources)
                .map_err(|refusal| OfflineKitOutcome::from(&refusal))?;
            match store.keep(&kit) {
                Ok(_) => Ok(()),
                Err(KeepError::Stale) => Err(OfflineKitOutcome::Stale),
                // The kit opened under the store's key above, so what is left is the store.
                Err(KeepError::Unopenable { .. } | KeepError::Store(_)) => {
                    Err(OfflineKitOutcome::StoreFailed)
                }
            }
        })
        .await?
    }

    /// The verified kit of the offer, once its offline token is found to be the kit's.
    fn open_offer(&self, offer: &KitOffer) -> Result<VerifiedKit, OfflineKitOutcome> {
        let decoded =
            |text: &Option<String>| text.as_deref().and_then(|text| STANDARD.decode(text).ok());
        let refused = |outcome, cause: &str| {
            log_refused(&offer.kit_id, outcome, Some(cause));
            outcome
        };
        let envelope = decoded(&offer.kit)
            .ok_or_else(|| refused(OfflineKitOutcome::Malformed, "the kit is not base64"))?;
        let kit = open(&envelope, &self.trusted_key, &self.agent_id).map_err(gate_outcome)?;
        if kit.kit().kit_id != offer.kit_id {
            return Err(refused(
                OfflineKitOutcome::Malformed,
                "the message names another kit",
            ));
        }
        let refused_token = |cause: &str| refused(OfflineKitOutcome::TokenRefused, cause);
        let token = decoded(&offer.offline_token)
            .ok_or_else(|| refused_token("the token is not base64"))?;
        let payload = token_envelope::open(&self.trusted_key, &token)
            .map_err(|error| refused_token(&error.to_string()))?;
        let token =
            OfflineToken::decode(payload).map_err(|error| refused_token(&error.to_string()))?;
        if !token.belongs_to(kit.kit()) {
            return Err(refused_token("the token is not this kit's"));
        }
        Ok(kit)
    }
}

/// Runs file work off the runtime's threads. A task that does not finish counts as a store that
/// failed.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, OfflineKitOutcome> {
    tokio::task::spawn_blocking(work).await.map_err(|error| {
        tracing::warn!(%error, "the offline kit's task did not finish");
        OfflineKitOutcome::StoreFailed
    })
}

/// The entry of a refusal that no step before logged. It holds no field of the kit but its ID.
fn log_refused(kit_id: &str, outcome: OfflineKitOutcome, error: Option<&str>) {
    tracing::warn!(kit_id, reason = ?outcome, error, "offline kit refused");
}

/// The answer for a kit the gate did not open.
fn gate_outcome(reason: InstructionRejectReason) -> OfflineKitOutcome {
    use InstructionRejectReason as Reason;
    match reason {
        Reason::Malformed => OfflineKitOutcome::Malformed,
        Reason::UnsupportedVersion => OfflineKitOutcome::UnsupportedVersion,
        Reason::UnknownKey => OfflineKitOutcome::UnknownKey,
        Reason::BadSignature => OfflineKitOutcome::BadSignature,
        Reason::NotForThisAgent => OfflineKitOutcome::NotForThisAgent,
    }
}

impl From<&KitRefusal> for OfflineKitOutcome {
    fn from(refusal: &KitRefusal) -> Self {
        match refusal {
            KitRefusal::PresetTakesNoKit => Self::PresetTakesNoKit,
            KitRefusal::OperatorNotAllowed => Self::OperatorNotAllowed,
            KitRefusal::DocumentUnavailable(_) => Self::DocumentUnavailable,
            KitRefusal::NotReadOnly(_) => Self::NotReadOnly,
            KitRefusal::NeedsServer => Self::NeedsServer,
            KitRefusal::ActuatorTest => Self::ActuatorTest,
        }
    }
}

#[cfg(test)]
mod tests;

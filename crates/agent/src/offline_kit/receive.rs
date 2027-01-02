//! A delivered offline kit, from the control message to the answer (design 5.7.2; ADR-593,
//! ADR-594, ADR-612).
//!
//! [`Receiver`] opens the kit ([`super::open`]), checks its offline token, and refuses an expired
//! kit, one this agent takes from nobody or from another operator, and a stale one, before any
//! document is fetched (ADR-615). It then has a [`KitFetcher`] fetch and cache the documents,
//! judges the kit ([`super::judge`]) and only then keeps it ([`KitStore::keep`]). The first step
//! that fails decides the answer, and a refused kit leaves the held one as it was.

use std::pin::Pin;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use shared_crypto::offline_token as token_envelope;
use shared_proto::{InstructionRejectReason, OfflineKit, OfflineKitOutcome, OfflineToken};

use super::store::{KeepError, KitStore};
use super::{KitDocuments, KitRefusal, VerifiedKit, judge, judge_holder, open};
use crate::identification::PlanSource;
use crate::oplog::error_chain;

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
    /// The registration record's owner and preset.
    pub owner_id: String,
    pub preset: String,
    /// Holds the agent's ID and the server's instruction key, which signs kits and offline
    /// tokens; a kit and its token are opened with both.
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
        let (owner_id, preset) = (self.owner_id.clone(), self.preset.clone());
        // Everything that can refuse the kit without a document comes before the fetch.
        let (kit, owner_id, preset) = blocking(move || {
            refuse_expired(&store, &kit)?;
            judge_holder(&kit, &preset, &owner_id)
                .map_err(|refusal| OfflineKitOutcome::from(&refusal))?;
            store
                .check_later(&kit)
                .map_err(|error| keep_outcome(&error))?;
            Ok::<_, OfflineKitOutcome>((kit, owner_id, preset))
        })
        .await??;
        let sources = self.fetcher.fetch(kit.kit()).await.map_err(|error| {
            let outcome = OfflineKitOutcome::DocumentUnavailable;
            log_refused(&offer.kit_id, outcome, Some(&error_chain(&error)));
            outcome
        })?;
        let store = Arc::clone(&self.store);
        blocking(move || {
            judge(&kit, &preset, &owner_id, &*sources, &*sources)
                .map_err(|refusal| OfflineKitOutcome::from(&refusal))?;
            // Again: the kit may have expired while its documents were fetched.
            refuse_expired(&store, &kit)?;
            store
                .keep(&kit)
                .map(|_| ())
                .map_err(|error| keep_outcome(&error))
        })
        .await?
    }

    /// The verified kit of the offer, once its offline token is found to be the kit's.
    fn open_offer(&self, offer: &KitOffer) -> Result<VerifiedKit, OfflineKitOutcome> {
        let refused = |outcome, cause: &str| {
            log_refused(&offer.kit_id, outcome, Some(cause));
            outcome
        };
        let refused_kit = |cause: &str| refused(OfflineKitOutcome::Malformed, cause);
        let refused_token = |cause: &str| refused(OfflineKitOutcome::TokenRefused, cause);
        let (trusted_key, agent_id) = (self.store.trusted_key(), self.store.agent_id());
        let envelope = decoded(offer.kit.as_deref())
            .map_err(|error| refused_kit(&format!("the kit: {}", error_chain(&error))))?;
        let kit = open(&envelope, trusted_key, agent_id).map_err(gate_outcome)?;
        if kit.kit().kit_id != offer.kit_id {
            return Err(refused_kit("the message names another kit"));
        }
        let token = decoded(offer.offline_token.as_deref())
            .map_err(|error| refused_token(&format!("the token: {}", error_chain(&error))))?;
        let payload = token_envelope::open(trusted_key, &token)
            .map_err(|error| refused_token(&error_chain(&error)))?;
        let token =
            OfflineToken::decode(payload).map_err(|error| refused_token(&error_chain(&error)))?;
        if !token.belongs_to(kit.kit()) {
            return Err(refused_token("the token is not this kit's"));
        }
        Ok(kit)
    }
}

/// Why an envelope of an offer gave no bytes.
#[derive(Debug, thiserror::Error)]
enum NoEnvelope {
    #[error("the message has no string for it")]
    Missing,
    #[error("it is not base64")]
    NotBase64(#[source] base64::DecodeError),
}

fn decoded(text: Option<&str>) -> Result<Vec<u8>, NoEnvelope> {
    STANDARD
        .decode(text.ok_or(NoEnvelope::Missing)?)
        .map_err(NoEnvelope::NotBase64)
}

/// Refuses a kit that has expired, as the store judges it now.
fn refuse_expired(store: &KitStore, kit: &VerifiedKit) -> Result<(), OfflineKitOutcome> {
    if store
        .expired(kit)
        .map_err(|_logged_by_the_store| OfflineKitOutcome::StoreFailed)?
    {
        log_refused(&kit.kit().kit_id, OfflineKitOutcome::Expired, None);
        return Err(OfflineKitOutcome::Expired);
    }
    Ok(())
}

/// The answer for a kit the store does not take. The store has logged why.
fn keep_outcome(error: &KeepError) -> OfflineKitOutcome {
    match error {
        KeepError::Stale => OfflineKitOutcome::Stale,
        // The kit opened under the store's key, so what is left is the store.
        KeepError::Unopenable { .. } | KeepError::Store(_) => OfflineKitOutcome::StoreFailed,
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

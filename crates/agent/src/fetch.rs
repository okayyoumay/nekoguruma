//! The agent's download leg (design 4.1, 8.2.6, 14.3, ADR-497 items 6 to 8): fetching what a
//! verified job instruction names, a document by its hash or the artifact by its hash, from the
//! object store through a presigned GET URL the server answers. An identification instruction also
//! names its plan by its hash, and through the plan the documents the plan lists (ADR-600). A
//! delivered offline kit names its documents and plan the same way, and the route is then asked by
//! the kit's ID in place of a job (ADR-615).
//!
//! - [`kit`]: the [`Fetcher`] as the source of an offline kit's documents
//! - [`route`]: `POST /api/v1/agent/downloads`, its strict answer and its classes
//! - [`store`]: the cache under `<state>/objects/`: the directory lock, the temporary area, the
//!   rename into a name that is the digest, and the check at every load
//!
//! One attempt ([`Fetcher::fetch`]) is: the cache, the token (exchanged only now that there is
//! work, as the uploader does), the route, the host rule, the GET into a temporary file while
//! hashing, the digest check and the rename. It ends in a [`Fetched`] or one [`FetchError`],
//! whose variant is the class:
//!
//! - [`FetchError::Retry`]: no answer, a cut, no progress, a refused or lapsed URL, a status of
//!   the GET that is not 200, a URL that breaks the host rule, a failed exchange: try again after
//!   the back-off
//! - [`FetchError::Unproven`]: the route's answer (the 200, or a status that would end the fetch)
//!   carries no valid proof of the server (ADR-504): nothing of it is acted on, the token is
//!   dropped and the retry waits the back-off's cap; never a refusal, which only a proved answer
//!   is
//! - [`FetchError::Refused`]: the server proved that it will not give this object (400, 404, 413,
//!   500, another 4xx, an answer that is not promised) or the object server's answer has no usable
//!   length: the fetch ends and the job cannot start
//! - [`FetchError::Local`]: the disk (or a cached name that is not a regular file): not retried by
//!   the library, and nothing is deleted or evicted
//! - [`FetchError::Mismatch`]: the full download's digest differs from the named hash; the
//!   temporary file is deleted and one more attempt is allowed. A second mismatch in a row for
//!   the object is [`FetchError::MismatchTwice`], and the object fails until a restart
//! - [`FetchError::NotNamed`]: neither the instruction or kit nor its plan names the digest;
//!   nothing is sent
//!
//! The library classes and the caller bounds: [`Fetcher::fetch_retrying`] is the simple bounded
//! loop with the control channel's back-off ([`Backoff`]). A stop is dropping the future: the
//! temporary file is deleted best effort and nothing is reported (the sweep at the next open
//! takes what this cannot). One fetch runs at a time per [`Fetcher`]; a second request for the
//! same digest then finds the cache. The job intake ([`crate::intake`], ADR-511) calls
//! [`Fetcher::fetch_all`] before a job's run, [`Fetcher::read_document`] for each document it
//! runs and [`Fetcher::read_plan`] for an identification job's plan; `connect` gives it the one `Fetcher` over the open cache.
//!
//! No interface here returns bytes that were not hashed against the instruction's hash:
//! [`Fetcher::read_document`] and [`Fetcher::read_plan`] return only bytes that matched, and [`Fetched`] names a file that
//! matched when it was returned (a reader of the path hashes it again, as `Artifact` does).
//!
//! Nothing here logs a URL, a token, a digest or a body: an event holds the kind, the class, a
//! fixed word and the status.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use diag_ir::plan::IdentificationPlan;
use shared_crypto::{RandomError, Signer};
use shared_proto::{JobInstruction, JobKind, MAX_ARTIFACT_BYTES, MAX_DOCUMENT_BYTES, OfflineKit};
use tokio::sync::{Mutex, MutexGuard};

use crate::answer_proof::Verifier;
use crate::control::ControlError;
use crate::control::backoff::Backoff;
use crate::control::dial::{AtPort, LoopbackPorts, PortDial};
use crate::control::exchange::{self, Fail};
use crate::data_token::Holder;
use crate::identity::AgentKey;
use crate::instruction::VerifiedInstruction;
use crate::registration::record::Record;
use crate::server_http::retry_after_secs;
use crate::uploader::http::{Client, Error as HttpError, GetBody};
use crate::uploader::routes::{Class, Failure, transport};
use route::{Downloads, Of, Want};
use store::{HashingWriter, Load, ObjectStore, StoreError, Stored, hex};

#[cfg(debug_assertions)]
pub mod command;
pub mod kit;
pub mod route;
pub mod store;

/// What an object is: the instruction names documents, an artifact and, for identification, a
/// plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Document,
    Artifact,
    /// An identification plan (`diag_ir::plan`).
    Plan,
}

impl Kind {
    /// The route's `kind` and the log's word.
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Document => "document",
            Kind::Artifact => "artifact",
            Kind::Plan => "plan",
        }
    }

    /// The cache's sub-directory.
    pub(crate) fn dir(self) -> &'static str {
        match self {
            Kind::Document => "documents",
            Kind::Artifact => "artifacts",
            Kind::Plan => "plans",
        }
    }
}

/// An object in the cache whose bytes hashed to its digest when this was returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    pub kind: Kind,
    pub path: PathBuf,
    pub length: u64,
}

/// An identification job's plan and the documents it lists, each as bytes that hashed to the hash
/// that names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanObjects {
    pub plan: Vec<u8>,
    /// The documents in the order [`IdentificationPlan::document_hashes`] gives; none when the
    /// plan's bytes do not decode, which whoever loads the plan reports.
    pub documents: Vec<([u8; 32], Vec<u8>)>,
}

/// The plan hash of an identification instruction.
fn identification_plan(instruction: &JobInstruction) -> Option<&[u8; 32]> {
    instruction
        .plan_hash
        .as_ref()
        .filter(|_| instruction.kind == JobKind::Identify)
}

/// What names the objects of a call, and what the route is asked by.
#[derive(Clone, Copy)]
enum Scope<'a> {
    /// A verified instruction's job. The documents its plan lists are in [`State::planned`].
    Job(&'a JobInstruction),
    /// A verified offline kit, with the documents its plan lists once the plan was fetched.
    Kit {
        kit: &'a OfflineKit,
        planned: &'a [[u8; 32]],
    },
}

impl<'a> Scope<'a> {
    fn job(instruction: &'a VerifiedInstruction) -> Self {
        Scope::Job(instruction.instruction())
    }

    /// Whether the object is named; `planned` is what the job's plan lists.
    fn names(self, kind: Kind, digest: &[u8; 32], planned: &HashSet<[u8; 32]>) -> bool {
        match self {
            Scope::Job(job) => match kind {
                Kind::Document => job.document_hashes.contains(digest) || planned.contains(digest),
                Kind::Artifact => job.artifact_hash.as_ref() == Some(digest),
                Kind::Plan => identification_plan(job) == Some(digest),
            },
            Scope::Kit { kit, planned } => match kind {
                Kind::Document => kit.document_hashes.contains(digest) || planned.contains(digest),
                Kind::Artifact => false,
                Kind::Plan => kit.plan_hash.as_ref() == Some(digest),
            },
        }
    }

    fn of(self) -> Of<'a> {
        match self {
            Scope::Job(job) => Of::Job {
                job_id: &job.job_id.0,
                generation: job.ownership_generation,
            },
            Scope::Kit { kit, .. } => Of::Kit {
                kit_id: &kit.kit_id,
            },
        }
    }
}

/// The plan's bytes and the documents they list; none when the bytes do not decode, which whoever
/// loads the plan reports.
async fn listed_documents(plan: Vec<u8>) -> Result<(Vec<u8>, Vec<[u8; 32]>), FetchError> {
    tokio::task::spawn_blocking(move || {
        let listed = IdentificationPlan::decode(&plan)
            .map(|decoded| decoded.document_hashes())
            .unwrap_or_default();
        (plan, listed)
    })
    .await
    .map_err(FetchError::Task)
}

/// Why an attempt gave no object. The class is the variant; no text holds a URL, a token, a
/// digest or a body.
#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("neither the instruction nor the kit names this object")]
    NotNamed,
    #[error("try again: {why}")]
    Retry {
        why: &'static str,
        status: Option<u16>,
        /// A usable `Retry-After` (1 to 60 seconds), which lengthens the wait.
        retry_after_secs: Option<u32>,
    },
    /// The exchange gave no token and the back-off goes to its cap, as the uploader's does: the
    /// session route said no (403 or 429), or its 200 was not proved by the server. It is retried
    /// and is never a refusal.
    #[error("try again: the token exchange gave no token")]
    ExchangeCapped,
    /// The route's answer was to be a result (or a refusal that ends the fetch) and is not proved
    /// by the server. It is retried at the cap and is never a refusal.
    #[error("try again: the answer is not proved by the server")]
    Unproven { status: Option<u16> },
    #[error("refused: {why}")]
    Refused {
        why: &'static str,
        status: Option<u16>,
    },
    #[error("local failure: {why}")]
    Local { why: &'static str },
    /// A blocking task of the cache did not finish; the source says how it ended.
    #[error("local failure: task")]
    Task(#[source] tokio::task::JoinError),
    #[error("the download's digest differs from the hash that names it")]
    Mismatch,
    #[error("two downloads in a row did not match the naming hash; no more until a restart")]
    MismatchTwice,
}

impl FetchError {
    /// The class's fixed word.
    pub fn class(&self) -> &'static str {
        match self {
            FetchError::NotNamed => "not-named",
            FetchError::Retry { .. } | FetchError::ExchangeCapped => "retry",
            FetchError::Unproven { .. } => "unproven",
            FetchError::Refused { .. } => "refused",
            FetchError::Local { .. } | FetchError::Task(_) => "local",
            FetchError::Mismatch => "mismatch",
            FetchError::MismatchTwice => "mismatch-twice",
        }
    }

    /// Whether another attempt may come out differently.
    pub fn may_retry(&self) -> bool {
        matches!(
            self,
            FetchError::Retry { .. }
                | FetchError::ExchangeCapped
                | FetchError::Unproven { .. }
                | FetchError::Mismatch
        )
    }

    fn status(&self) -> Option<u16> {
        match self {
            FetchError::Retry { status, .. }
            | FetchError::Refused { status, .. }
            | FetchError::Unproven { status } => *status,
            _ => None,
        }
    }

    fn retry(why: &'static str, status: Option<u16>) -> Self {
        FetchError::Retry {
            why,
            status,
            retry_after_secs: None,
        }
    }

    fn of(failure: &Failure) -> Self {
        match failure.class {
            // `Abandon` is begin's alone; the download route never gives it.
            Class::PassOver | Class::Abandon => FetchError::Refused {
                why: failure.why,
                status: failure.status,
            },
            Class::Unproven => FetchError::Unproven {
                status: failure.status,
            },
            Class::Retry | Class::Reauthenticate => FetchError::Retry {
                why: failure.why,
                status: failure.status,
                retry_after_secs: failure.retry_after_secs,
            },
        }
    }
}

impl From<StoreError> for FetchError {
    fn from(error: StoreError) -> Self {
        FetchError::Local {
            why: match error {
                StoreError::NotRegular => "not-regular",
                StoreError::InUse => "in-use",
                StoreError::Dir(_) => "directory",
                StoreError::Io(_) | StoreError::Random(_) => "io",
            },
        }
    }
}

/// The bounds of a download, in bytes.
#[derive(Debug, Clone, Copy)]
struct Limits {
    document: u64,
    artifact: u64,
}

impl Limits {
    fn of(self, kind: Kind) -> u64 {
        match kind {
            Kind::Document | Kind::Plan => self.document,
            Kind::Artifact => self.artifact,
        }
    }
}

/// What is shared between attempts and changes: only ever touched with the lock held, which is
/// also what makes one fetch run at a time.
struct State {
    /// The token, held only while a call has work; dropped at its end and by a 401.
    holder: Holder,
    /// The documents the plan of the call in progress lists, which are named as the
    /// instruction's own are; empty outside [`Fetcher::plan_objects`] and after it.
    planned: HashSet<[u8; 32]>,
    /// Digest mismatches in a row, per object.
    mismatches: HashMap<(Kind, [u8; 32]), u8>,
    /// A cached file that failed its check is warned about once per kind.
    warned: HashSet<Kind>,
}

/// What the fetcher is wired to; tests replace the client, the dial, the signer and the random
/// source.
pub(crate) struct Seams {
    pub(crate) client: Client,
    pub(crate) dial: Arc<dyn PortDial>,
    pub(crate) signer: Arc<dyn Signer + Send + Sync>,
    pub(crate) random: fn() -> Result<[u8; 32], RandomError>,
}

/// The download leg of one registered agent.
pub struct Fetcher {
    store: Arc<ObjectStore>,
    downloads: Downloads,
    client: Client,
    dial: Arc<dyn PortDial>,
    signer: Arc<dyn Signer + Send + Sync>,
    random: fn() -> Result<[u8; 32], RandomError>,
    verifier: Arc<Verifier>,
    host: String,
    port: u16,
    limits: Limits,
    state: Mutex<State>,
}

impl std::fmt::Debug for Fetcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fetcher").finish_non_exhaustive()
    }
}

impl Fetcher {
    /// The fetcher of the registered agent `record` (whose key is `key`) over the open `store`.
    /// It sends nothing until an object is asked for.
    pub fn new(record: &Record, key: &AgentKey, store: ObjectStore) -> Result<Self, ControlError> {
        let seams = Seams {
            client: Client::loopback(),
            dial: Arc::new(LoopbackPorts),
            signer: key.signer(),
            random: shared_crypto::random_32,
        };
        Self::with_seams(record, &key.public_key(), store, seams)
    }

    pub(crate) fn with_seams(
        record: &Record,
        key: &shared_crypto::PublicKey,
        store: ObjectStore,
        seams: Seams,
    ) -> Result<Self, ControlError> {
        if key.fingerprint_hex() != record.agent_key_fingerprint {
            return Err(ControlError::KeyMismatch);
        }
        let origin = record.origin()?;
        let verifier = Arc::new(Verifier::from_record(record)?);
        Ok(Self {
            store: Arc::new(store),
            downloads: Downloads::new(
                seams.client.clone(),
                origin.clone(),
                Arc::clone(&verifier),
                seams.random,
            ),
            client: seams.client,
            dial: seams.dial,
            signer: seams.signer,
            random: seams.random,
            verifier,
            host: origin.host_header(),
            port: origin.port(),
            limits: Limits {
                document: MAX_DOCUMENT_BYTES,
                artifact: MAX_ARTIFACT_BYTES,
            },
            state: Mutex::new(State {
                holder: Holder::new("fetch"),
                planned: HashSet::new(),
                mismatches: HashMap::new(),
                warned: HashSet::new(),
            }),
        })
    }

    /// Other bounds, so that a test need not move 16 MiB.
    #[cfg(test)]
    pub(crate) fn with_limits(mut self, document: u64, artifact: u64) -> Self {
        self.limits = Limits { document, artifact };
        self
    }

    /// The lock, with no token and no plan's documents left from an earlier call (one that was
    /// dropped left them).
    async fn begin_call(&self) -> MutexGuard<'_, State> {
        let mut state = self.state.lock().await;
        state.holder.clear();
        state.planned.clear();
        state
    }

    /// One attempt to have the object `digest` of `kind` in the cache. Only a digest the
    /// instruction names is fetched.
    pub async fn fetch(
        &self,
        instruction: &VerifiedInstruction,
        kind: Kind,
        digest: &[u8; 32],
    ) -> Result<Fetched, FetchError> {
        #[cfg(test)]
        let _gate = tests::gate();
        let mut state = self.begin_call().await;
        let got = self
            .attempt(&mut state, Scope::job(instruction), kind, digest, false)
            .await;
        state.holder.clear();
        got.map(|(object, _)| object)
    }

    /// [`Fetcher::fetch`] up to `attempts` times (at least one) while the error may retry, with
    /// the control channel's back-off between attempts (a longer `Retry-After` the server named
    /// lengthens a wait). The token is kept across the attempts and dropped at the end.
    pub async fn fetch_retrying(
        &self,
        instruction: &VerifiedInstruction,
        kind: Kind,
        digest: &[u8; 32],
        attempts: u32,
    ) -> Result<Fetched, FetchError> {
        self.call(Scope::job(instruction), kind, digest, attempts, false)
            .await
            .map(|(object, _)| object)
    }

    /// One object of `scope` under a lock and a token of its own, up to `attempts` times; its
    /// bytes are returned only with `keep`.
    async fn call(
        &self,
        scope: Scope<'_>,
        kind: Kind,
        digest: &[u8; 32],
        attempts: u32,
        keep: bool,
    ) -> Result<(Fetched, Vec<u8>), FetchError> {
        #[cfg(test)]
        let _gate = tests::gate();
        let mut state = self.begin_call().await;
        let got = self
            .retrying(&mut state, scope, kind, digest, attempts, keep)
            .await;
        state.holder.clear();
        got
    }

    /// Every document the instruction names, then its artifact, then an identification
    /// instruction's plan and the documents the plan lists, each as [`Fetcher::fetch_retrying`]
    /// with `attempts`; the first object that fails ends it. The order is the instruction's, then
    /// the plan's.
    pub async fn fetch_all(
        &self,
        instruction: &VerifiedInstruction,
        attempts: u32,
    ) -> Result<Vec<Fetched>, FetchError> {
        let named = instruction.instruction();
        let wanted = named
            .document_hashes
            .iter()
            .map(|hash| (Kind::Document, hash))
            .chain(
                named
                    .artifact_hash
                    .iter()
                    .map(|hash| (Kind::Artifact, hash)),
            );
        #[cfg(test)]
        let _gate = tests::gate();
        let mut state = self.begin_call().await;
        let mut fetched = Vec::new();
        let mut outcome = Ok(());
        let scope = Scope::job(instruction);
        for (kind, digest) in wanted {
            match self
                .retrying(&mut state, scope, kind, digest, attempts, false)
                .await
            {
                Ok((object, _)) => fetched.push(object),
                Err(error) => {
                    outcome = Err(error);
                    break;
                }
            }
        }
        if outcome.is_ok() && identification_plan(named).is_some() {
            match self
                .plan_objects(&mut state, instruction, attempts, false)
                .await
            {
                Ok((objects, _)) => fetched.extend(objects),
                Err(error) => outcome = Err(error),
            }
        }
        state.holder.clear();
        outcome.map(|()| fetched)
    }

    /// The bytes of a document the instruction names, fetched when the cache lacks it: only bytes
    /// that hashed to the instruction's hash, read within the document bound. The read and its
    /// hash are one load, made under the fetcher's lock, so no other task's commit or delete
    /// interleaves with it.
    pub async fn read_document(
        &self,
        instruction: &VerifiedInstruction,
        digest: &[u8; 32],
        attempts: u32,
    ) -> Result<Vec<u8>, FetchError> {
        let scope = Scope::job(instruction);
        self.call(scope, Kind::Document, digest, attempts, true)
            .await
            .map(|(_, bytes)| bytes)
    }

    /// The plan of an identification instruction and the documents it lists, fetched when the
    /// cache lacks them: only bytes that hashed to the instruction's plan hash and, for a
    /// document, to the hash the plan lists it by.
    pub async fn read_plan(
        &self,
        instruction: &VerifiedInstruction,
        attempts: u32,
    ) -> Result<PlanObjects, FetchError> {
        #[cfg(test)]
        let _gate = tests::gate();
        let mut state = self.begin_call().await;
        let got = self
            .plan_objects(&mut state, instruction, attempts, true)
            .await;
        state.holder.clear();
        got.map(|(_, objects)| objects)
    }

    /// The plan, then each document it lists; the documents' bytes are kept only with `keep`.
    async fn plan_objects(
        &self,
        state: &mut State,
        instruction: &VerifiedInstruction,
        attempts: u32,
        keep: bool,
    ) -> Result<(Vec<Fetched>, PlanObjects), FetchError> {
        let hash = *identification_plan(instruction.instruction()).ok_or(FetchError::NotNamed)?;
        let scope = Scope::job(instruction);
        let (object, plan) = self
            .retrying(state, scope, Kind::Plan, &hash, attempts, true)
            .await?;
        // The bytes hashed to the signed plan hash, so the documents they list are named by the
        // instruction.
        let (plan, listed) = listed_documents(plan).await?;
        state.planned = listed.iter().copied().collect();
        let mut fetched = vec![object];
        let mut documents = Vec::new();
        for digest in listed {
            let (object, bytes) = self
                .retrying(state, scope, Kind::Document, &digest, attempts, keep)
                .await?;
            fetched.push(object);
            if keep {
                documents.push((digest, bytes));
            }
        }
        state.planned.clear();
        Ok((fetched, PlanObjects { plan, documents }))
    }

    async fn retrying(
        &self,
        state: &mut State,
        scope: Scope<'_>,
        kind: Kind,
        digest: &[u8; 32],
        attempts: u32,
        keep: bool,
    ) -> Result<(Fetched, Vec<u8>), FetchError> {
        let attempts = attempts.max(1);
        let mut backoff = Backoff::new();
        let mut attempt = 1;
        loop {
            let error = match self.attempt(state, scope, kind, digest, keep).await {
                Ok(object) => return Ok(object),
                Err(error) => error,
            };
            if !error.may_retry() || attempt >= attempts {
                tracing::warn!(
                    kind = kind.as_str(),
                    class = error.class(),
                    status = ?error.status(),
                    attempts = attempt,
                    "an object was not fetched"
                );
                return Err(error);
            }
            tracing::debug!(
                kind = kind.as_str(),
                class = error.class(),
                status = ?error.status(),
                attempt,
                "a fetch attempt will be retried"
            );
            let hint = match error {
                FetchError::Retry {
                    retry_after_secs, ..
                } => retry_after_secs,
                FetchError::ExchangeCapped | FetchError::Unproven { .. } => {
                    backoff.cap();
                    None
                }
                _ => None,
            };
            tokio::time::sleep(backoff.wait(hint)).await;
            backoff.after_wait();
            attempt += 1;
        }
    }

    async fn attempt(
        &self,
        state: &mut State,
        scope: Scope<'_>,
        kind: Kind,
        digest: &[u8; 32],
        keep: bool,
    ) -> Result<(Fetched, Vec<u8>), FetchError> {
        if !scope.names(kind, digest, &state.planned) {
            return Err(FetchError::NotNamed);
        }
        let max = self.limits.of(kind);
        // A cached object is used with no request and no exchange.
        let store = Arc::clone(&self.store);
        let wanted = *digest;
        let (loaded, bytes) = tokio::task::spawn_blocking(move || {
            if keep {
                store.read(kind, &wanted, max)
            } else {
                store
                    .load(kind, &wanted, max)
                    .map(|load| (load, Vec::new()))
            }
        })
        .await
        .map_err(FetchError::Task)??;
        match loaded {
            Load::Hit { path, length } => return Ok((Fetched { kind, path, length }, bytes)),
            Load::Deleted => {
                if state.warned.insert(kind) {
                    tracing::warn!(
                        kind = kind.as_str(),
                        "a cached object did not match its hash and was deleted"
                    );
                }
            }
            Load::Miss => {}
        }
        if state.mismatches.get(&(kind, *digest)).copied().unwrap_or(0) >= 2 {
            return Err(FetchError::MismatchTwice);
        }
        let sha = hex(digest);
        let want = Want {
            of: scope.of(),
            kind,
            sha256: &sha,
        };
        let target = self.target(state, &want).await?;
        let store = Arc::clone(&self.store);
        let (tmp, file) = tokio::task::spawn_blocking(move || store.begin())
            .await
            .map_err(FetchError::Task)??;
        let got = self
            .client
            .get(
                target.port(),
                target.pin(),
                target.target(),
                target.host(),
                max,
                HashingWriter::new(file),
            )
            .await;
        let got = match got {
            Ok(got) => got,
            Err(HttpError::Write(_)) => return Err(FetchError::Local { why: "write" }),
            Err(error) => return Err(FetchError::of(&transport(error))),
        };
        let writer = match got.body {
            GetBody::Complete { writer, .. } => writer,
            GetBody::BadLength => {
                return Err(FetchError::Refused {
                    why: "get-length",
                    status: Some(got.status),
                });
            }
            GetBody::Unread => {
                let why = if (300..400).contains(&got.status) {
                    "get-redirect"
                } else {
                    "get-status"
                };
                // As `routes::judge` does, a wait is taken from the server only for 429 and 503.
                let hint = matches!(got.status, 429 | 503)
                    .then(|| retry_after_secs(got.retry_after.as_deref()))
                    .flatten();
                return Err(FetchError::Retry {
                    why,
                    status: Some(got.status),
                    retry_after_secs: hint,
                });
            }
        };
        let store = Arc::clone(&self.store);
        let wanted = *digest;
        let stored = tokio::task::spawn_blocking(move || store.commit(tmp, writer, kind, &wanted))
            .await
            .map_err(FetchError::Task)??;
        let (path, length) = match stored {
            Stored::Done { path, length } => (path, length),
            Stored::Mismatch => {
                let streak = state.mismatches.entry((kind, *digest)).or_default();
                *streak += 1;
                return Err(if *streak >= 2 {
                    FetchError::MismatchTwice
                } else {
                    FetchError::Mismatch
                });
            }
        };
        state.mismatches.remove(&(kind, *digest));
        let bytes = if keep {
            // The bytes come from a load that hashes them, not from what was streamed.
            let store = Arc::clone(&self.store);
            match tokio::task::spawn_blocking(move || store.read(kind, &wanted, max))
                .await
                .map_err(FetchError::Task)??
            {
                (Load::Hit { .. }, bytes) => bytes,
                _ => return Err(FetchError::Local { why: "changed" }),
            }
        } else {
            Vec::new()
        };
        Ok((Fetched { kind, path, length }, bytes))
    }

    /// The GET URL: the token (exchanged now when there is none), the route, and after a 401 one
    /// new exchange and one repeat; a second 401 is a retry. An answer the server did not prove
    /// drops the token and is [`FetchError::Unproven`].
    async fn target(
        &self,
        state: &mut State,
        want: &Want<'_>,
    ) -> Result<crate::uploader::part_url::PartTarget, FetchError> {
        let mut repeated = false;
        loop {
            let token = self.ensure_token(state).await?;
            let mut failure = match self.downloads.url(&token, want).await {
                Ok(target) => {
                    state.holder.proved();
                    return Ok(target);
                }
                Err(failure) => failure,
            };
            if failure.class == Class::Reauthenticate
                && state.holder.unauthorized(&mut repeated, &mut failure)
            {
                continue;
            }
            if failure.class == Class::Unproven {
                state.holder.unproven(failure.status);
            }
            return Err(FetchError::of(&failure));
        }
    }

    async fn ensure_token(&self, state: &mut State) -> Result<String, FetchError> {
        let at = AtPort {
            dial: &*self.dial,
            port: self.port,
        };
        let seams = exchange::Seams {
            dial: &at,
            signer: &*self.signer,
            random: self.random,
            verifier: &self.verifier,
            host: &self.host,
        };
        state.holder.ensure(&seams).await.map_err(|how| match how {
            Fail::Ord => FetchError::retry("exchange", None),
            Fail::RetryAfter(secs) => FetchError::Retry {
                why: "exchange",
                status: None,
                retry_after_secs: Some(secs),
            },
            Fail::Cap => FetchError::ExchangeCapped,
        })
    }
}

#[cfg(test)]
mod tests;

//! An offline kit's documents (design 5.7.2, 14.3; ADR-612, ADR-615): the [`Fetcher`] as the
//! [`KitFetcher`] of a delivered kit. It fetches the documents the kit lists, then the kit's plan
//! and the documents that plan names, into the cache the jobs use, naming the kit to the download
//! route. The fetcher's lock is taken for one object at a time, so a job's fetch is not held up
//! for a whole kit.

use std::io;
use std::sync::Arc;

use shared_proto::OfflineKit;

use super::store::{Load, ObjectStore, hex};
use super::{FetchError, Fetcher, Kind, Limits, Scope, listed_documents};
use crate::identification::{PlanSource, PlanSourceError};
use crate::offline_kit::KitDocuments;
use crate::offline_kit::receive::{Fetching, KitFetchError, KitFetcher, KitSources};

/// The most attempts at each object of a kit. A kit that is not fetched is refused, and the
/// server sends one again at its next issue.
const ATTEMPTS: u32 = 3;

impl KitFetcher for Fetcher {
    fn fetch<'a>(&'a self, kit: &'a OfflineKit) -> Fetching<'a> {
        Box::pin(async move {
            let cached = self
                .fetch_kit(kit)
                .await
                .map_err(|error| KitFetchError(Box::new(error)))?;
            Ok(Box::new(cached) as Box<dyn KitSources>)
        })
    }
}

impl Fetcher {
    async fn fetch_kit(&self, kit: &OfflineKit) -> Result<CachedKit, FetchError> {
        let scope = Scope::Kit { kit, planned: &[] };
        for digest in &kit.document_hashes {
            self.call(scope, Kind::Document, digest, ATTEMPTS, false)
                .await?;
        }
        if let Some(hash) = &kit.plan_hash {
            let (_, plan) = self.call(scope, Kind::Plan, hash, ATTEMPTS, true).await?;
            // The bytes hashed to the signed plan hash, so the documents they list are named by
            // the kit.
            let (_, planned) = listed_documents(plan).await?;
            let scope = Scope::Kit {
                kit,
                planned: &planned,
            };
            for digest in &planned {
                self.call(scope, Kind::Document, digest, ATTEMPTS, false)
                    .await?;
            }
        }
        Ok(CachedKit {
            store: Arc::clone(&self.store),
            limits: self.limits,
        })
    }
}

/// A fetched kit's documents and plan, read from the cache. Each read hashes the bytes again.
struct CachedKit {
    store: Arc<ObjectStore>,
    limits: Limits,
}

impl CachedKit {
    fn read(&self, kind: Kind, digest: &[u8; 32]) -> io::Result<Vec<u8>> {
        match self.store.read(kind, digest, self.limits.of(kind)) {
            Ok((Load::Hit { .. }, bytes)) => Ok(bytes),
            Ok((Load::Miss | Load::Deleted, _)) => Err(io::ErrorKind::NotFound.into()),
            Err(error) => Err(io::Error::other(error)),
        }
    }
}

impl KitDocuments for CachedKit {
    fn document(&self, digest: &[u8; 32]) -> io::Result<Vec<u8>> {
        self.read(Kind::Document, digest)
    }
}

impl PlanSource for CachedKit {
    fn plan(&self, plan_hash: &[u8; 32]) -> Result<Vec<u8>, PlanSourceError> {
        self.read(Kind::Plan, plan_hash).map_err(|source| {
            if source.kind() == io::ErrorKind::NotFound {
                PlanSourceError::NotFound(hex(plan_hash))
            } else {
                PlanSourceError::Unreadable {
                    hash: hex(plan_hash),
                    source,
                }
            }
        })
    }
}

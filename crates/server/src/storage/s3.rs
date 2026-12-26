//! The S3 object store (design 13, 14.3; ADR-492): a bucket on the bundled object server
//! (ADR-491), reached over TLS on `127.0.0.1` with presigned requests.
//!
//! Every request is a presigned `https` URL built by rusty-s3 (SigV4, path style, region
//! `us-east-1`) and sent by [`http`], one request per connection, to a peer that presents the
//! pinned certificate only (ADR-505). The rules the code keeps:
//!
//! - [`S3Store::open`] makes the bucket ready: HeadBucket, and CreateBucket when it is absent
//!   (an answer that the bucket exists and is ours counts as present). A refused or unusable
//!   answer ends it at once; a connection failure or a 5xx is retried every 100 ms until the
//!   ready budget (30 s) is spent. A peer that does not present the pinned certificate
//!   ([`StoreError::Untrusted`]) counts as an unreachable server: it is retried too, since a
//!   process sharing the port can catch a connection that the object server would have had.
//! - Parts are checked by the store, never trusted to the object server: before a completion the
//!   listing must be numbered consecutively from 1, every part but the last at least 5 MiB, the
//!   sizes must add up to the length the caller names, and the total may not pass 4 GiB. The
//!   completed object is then read back, streamed through SHA-256, and compared with the length
//!   and digest the caller names (the data channel's end-to-end check, design 14.3). A mismatch
//!   deletes the object first and is answered only once nothing is left.
//! - Complete and delete on one key take the key's lock (in this process only); the other calls
//!   take none. The read-back of a retry reads whatever object the key holds, so a completion
//!   whose answer was lost is finished by calling it again.
//! - Deleting a key lists the uploads whose key starts with it, aborts those whose key is exactly
//!   it, and repeats (at most three rounds, since a writer may start another upload meanwhile),
//!   then deletes the object. Deleting what is not there succeeds.
//! - A completion that the object server answers with a 500 `InternalError` is tried again, from
//!   the listing, after 100 ms and then 400 ms, with a warning at most once a minute; the third
//!   such answer is the error (ADR-581). Apart from that and the bucket's readiness, no request is retried,
//!   none follows a redirect, no connection is reused, and every wait is bounded: control
//!   requests by 30 s, a body being read by 30 s of silence and no total.
//!   Responses are bounded too: XML by 4 MiB, an error body by 64 KiB (the rest is not read).
//! - Nothing is logged or put into an error from a URL, a key, an upload ID or a message the
//!   object server sent: an error is an operation, an HTTP status or an `ErrorKind`. An answer
//!   the store does not accept also keeps its error code and request ID, each only if it has the
//!   expected characters and length (ADR-563).

mod http;
#[cfg(test)]
mod tests;
mod xml;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hyper::Method;
use jiff::Timestamp;
use ngr_pinned_tls::CertPin;
use rusty_s3::actions::{
    CompleteMultipartUpload, CompleteMultipartUploadResponse, CreateMultipartUpload, ListParts,
};
use rusty_s3::{Bucket, Credentials as S3Credentials, S3Action, UrlStyle};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::time::Instant;
use url::Url;

use super::{
    GET_URL_EXPIRY, GetUrl, MAX_PARTS, MAX_UPLOAD_ID_LEN, MultipartStore, ObjectBody, ObjectKey,
    PART_URL_EXPIRY, Part, PartUrl, StoreError, StoreFuture, UnfinishedUpload, UnfinishedUploads,
    Upload, UploadId,
};
use crate::config::is_valid_bucket;
use crate::object_server::Credentials;
use xml::ErrorCode;

/// The error behind a [`StoreError`] that the store keeps as its source.
type Cause = Box<dyn std::error::Error + Send + Sync>;

/// The region the requests are signed for (the object server's default).
const REGION: &str = "us-east-1";
/// The most rounds of listing and aborting a delete makes before it deletes the object.
const DELETE_ROUNDS: usize = 3;
/// The most pages a listing may take, so that a server that never stops truncating ends it.
const MAX_PAGES: usize = 1000;
/// The most bytes of a key or marker the store passes back to the object server.
const MAX_MARKER_LEN: usize = 1024;

/// The bounds of the store. The defaults are the constants of the module's documentation; tests
/// shorten them.
#[derive(Debug, Clone)]
#[doc(hidden)]
pub struct Tuning {
    /// The budget of [`S3Store::open`] for the bucket to become ready.
    pub ready_timeout: Duration,
    /// The pause between two attempts at the bucket.
    pub retry_interval: Duration,
    /// The bound of a control request: connect, send, head and body together.
    pub request_timeout: Duration,
    /// The longest silence in a body being read.
    pub read_idle_timeout: Duration,
    /// How long the store's own presigned requests are valid.
    pub url_expiry: Duration,
    /// The page size of a listing (parts, uploads).
    pub page_size: u16,
    /// The longest XML answer read.
    pub max_xml_bytes: usize,
    /// The longest error body read.
    pub max_error_bytes: usize,
    /// The smallest part that is not the last.
    pub min_part_bytes: u64,
    /// The largest object.
    pub max_object_bytes: u64,
    /// The pauses before the further attempts at a completion that the object server answered
    /// with a 500 `InternalError` (ADR-581): one attempt more than there are pauses.
    pub complete_retry_delays: Vec<Duration>,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning {
            ready_timeout: Duration::from_secs(30),
            retry_interval: Duration::from_millis(100),
            request_timeout: Duration::from_secs(30),
            read_idle_timeout: Duration::from_secs(30),
            url_expiry: Duration::from_secs(60),
            page_size: 1000,
            max_xml_bytes: 4 * 1024 * 1024,
            max_error_bytes: 64 * 1024,
            min_part_bytes: 5 * 1024 * 1024,
            max_object_bytes: 4 * 1024 * 1024 * 1024,
            complete_retry_delays: vec![Duration::from_millis(100), Duration::from_millis(400)],
        }
    }
}

/// The S3 object store. Cheap to clone behind an [`Arc`].
pub struct S3Store {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for S3Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("S3Store")
    }
}

struct Inner {
    bucket: Bucket,
    credentials: S3Credentials,
    client: http::Client,
    /// The pin of the object server's certificate, which the URLs handed out carry.
    pin: CertPin,
    tuning: Tuning,
    /// One mutex per key in use; an entry nobody holds is dropped at the next call.
    locks: Mutex<HashMap<ObjectKey, Arc<tokio::sync::Mutex<()>>>>,
    /// When a repeated completion was last logged (ADR-581 item 4).
    retry_logged: Mutex<Option<std::time::Instant>>,
}

/// What a request answered: the status, the head and the body read (bounded).
struct Reply {
    status: u16,
    body: Vec<u8>,
    /// The body was longer than the bound; the rest was not read.
    truncated: bool,
    /// The head's request ID, if it has the expected form.
    request_id: Option<String>,
}

impl Reply {
    /// The [`StoreError::Server`] for this answer, with its error code and request ID.
    fn server_error(&self, op: &'static str, source: Option<Cause>) -> StoreError {
        StoreError::Server {
            op,
            status: self.status,
            code: xml::kept_code(&self.body),
            request_id: self.request_id.clone(),
            source,
        }
    }
}

/// A repeated completion is logged at most this often, so a lasting failure of the object server
/// does not fill the log (ADR-581 item 4).
const RETRY_LOG_EVERY: Duration = Duration::from_secs(60);

/// Whether `error` is the object server's 500 `InternalError`, the answer a completion may be
/// repeated after (ADR-581).
fn is_internal_error(error: &StoreError) -> bool {
    matches!(
        error,
        StoreError::Server { status: 500, code: Some(code), .. } if code == "InternalError"
    )
}

/// A listing, or that the upload it asked about is gone.
enum Listing<T> {
    Found(T),
    Gone,
}

/// An upload of the listing; the start time is `None` if it did not read.
struct ListedUpload {
    key: ObjectKey,
    id: UploadId,
    initiated: Option<std::time::SystemTime>,
}

/// A part with the entity tag that completing the upload names; the tag never leaves the store.
struct RawPart {
    number: u16,
    size: u64,
    etag: String,
}

impl S3Store {
    /// Makes the bucket `bucket` ready on the object server at `127.0.0.1:port`, whose certificate
    /// has the pin `pin`, and returns the store: HeadBucket, then CreateBucket if it is absent, retried as the module's
    /// documentation says. The future owns what it needs (the credentials are copied at the
    /// call), so the caller may race it against the object server's child ending.
    pub fn open(
        port: u16,
        credentials: &Credentials,
        pin: &CertPin,
        bucket: &str,
        tuning: Tuning,
    ) -> StoreFuture<'static, S3Store> {
        let made = Inner::new(port, credentials, pin, bucket, tuning);
        Box::pin(async move {
            let inner = Arc::new(made?);
            inner.ready().await?;
            tracing::info!("object store ready");
            Ok(S3Store { inner })
        })
    }
}

impl Inner {
    fn new(
        port: u16,
        credentials: &Credentials,
        pin: &CertPin,
        bucket: &str,
        tuning: Tuning,
    ) -> Result<Inner, StoreError> {
        if !is_valid_bucket(bucket) {
            return Err(StoreError::Refused {
                op: "use the bucket name",
                source: None,
            });
        }
        let endpoint: Url = format!("https://127.0.0.1:{port}")
            .parse()
            .map_err(|error| StoreError::Refused {
                op: "build the endpoint",
                source: Some(Box::new(error)),
            })?;
        let bucket =
            Bucket::new(endpoint, UrlStyle::Path, bucket.to_owned(), REGION).map_err(|error| {
                StoreError::Refused {
                    op: "build the bucket's URL",
                    source: Some(Box::new(error)),
                }
            })?;
        Ok(Inner {
            bucket,
            credentials: S3Credentials::new(credentials.access_key(), credentials.expose_secret()),
            client: http::Client::new(port, *pin),
            pin: *pin,
            tuning,
            locks: Mutex::new(HashMap::new()),
            retry_logged: Mutex::new(None),
        })
    }

    async fn lock_key(&self, key: &ObjectKey) -> tokio::sync::OwnedMutexGuard<()> {
        let mutex = {
            let mut locks = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
            locks.retain(|_, mutex| Arc::strong_count(mutex) > 1);
            Arc::clone(locks.entry(key.clone()).or_default())
        };
        mutex.lock_owned().await
    }

    /// Sends a request and reads its whole answer (bounded by `limit` bytes), all within the
    /// control timeout.
    async fn exchange(
        &self,
        op: &'static str,
        method: Method,
        url: Url,
        body: Option<Vec<u8>>,
        limit: usize,
    ) -> Result<Reply, StoreError> {
        let work = async {
            let response = self.client.send(op, method, &url, body).await?;
            let status = response.status;
            // An error answer is read up to the error bound, whatever the success bound.
            let limit = if status == 200 {
                limit
            } else {
                limit.min(self.tuning.max_error_bytes)
            };
            let request_id = response.request_id();
            let (body, truncated) = response.collect(limit).await?;
            Ok(Reply {
                status,
                body,
                truncated,
                request_id,
            })
        };
        tokio::time::timeout(self.tuning.request_timeout, work)
            .await
            .map_err(|error| StoreError::Io {
                op,
                kind: std::io::ErrorKind::TimedOut,
                source: Some(Box::new(error)),
            })?
    }

    /// `exchange` for a request whose answer on success is XML.
    async fn exchange_xml(
        &self,
        op: &'static str,
        method: Method,
        url: Url,
        body: Option<Vec<u8>>,
    ) -> Result<Reply, StoreError> {
        let limit = self.tuning.max_xml_bytes;
        self.exchange(op, method, url, body, limit).await
    }

    /// `exchange` for a request whose answer is only judged by its status, and by the code of an
    /// error body.
    async fn exchange_status(
        &self,
        op: &'static str,
        method: Method,
        url: Url,
        body: Option<Vec<u8>>,
    ) -> Result<Reply, StoreError> {
        let limit = self.tuning.max_error_bytes;
        self.exchange(op, method, url, body, limit).await
    }

    /// The error for a status the operation does not expect: a refusal for 401 and 403, else the
    /// server error that names the answer.
    fn unexpected(op: &'static str, reply: &Reply) -> StoreError {
        match reply.status {
            401 | 403 => StoreError::Refused { op, source: None },
            _ => reply.server_error(op, None),
        }
    }

    fn expiry(&self) -> Duration {
        self.tuning.url_expiry
    }

    // --- the bucket ---

    /// Waits until the bucket exists (the module's first rule).
    async fn ready(&self) -> Result<(), StoreError> {
        let deadline = Instant::now() + self.tuning.ready_timeout;
        let mut last = StoreError::Io {
            op: "reach the object server",
            kind: std::io::ErrorKind::TimedOut,
            source: None,
        };
        loop {
            match tokio::time::timeout_at(deadline, self.ensure_bucket()).await {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(error)) if is_transient(&error) => last = error,
                Ok(Err(error)) => return Err(error),
                Err(_) => return Err(last),
            }
            if tokio::time::timeout_at(deadline, tokio::time::sleep(self.tuning.retry_interval))
                .await
                .is_err()
            {
                return Err(last);
            }
        }
    }

    async fn ensure_bucket(&self) -> Result<(), StoreError> {
        const OP: &str = "check the bucket";
        let url = self
            .bucket
            .head_bucket(Some(&self.credentials))
            .sign(self.expiry());
        let reply = self.exchange_status(OP, Method::HEAD, url, None).await?;
        match reply.status {
            200 => Ok(()),
            404 => self.create_bucket().await,
            _ => Err(Inner::unexpected(OP, &reply)),
        }
    }

    async fn create_bucket(&self) -> Result<(), StoreError> {
        const OP: &str = "create the bucket";
        let url = self
            .bucket
            .create_bucket(&self.credentials)
            .sign(self.expiry());
        let reply = self.exchange_status(OP, Method::PUT, url, None).await?;
        match reply.status {
            200 => Ok(()),
            // Another start made it between the check and the create.
            409 if xml::error_code(&reply.body) == ErrorCode::BucketAlreadyOwnedByYou => Ok(()),
            409 => Err(StoreError::Refused {
                op: OP,
                source: None,
            }),
            _ => Err(Inner::unexpected(OP, &reply)),
        }
    }

    // --- begin ---

    async fn begin(&self) -> Result<Upload, StoreError> {
        const OP: &str = "start an upload";
        let key = ObjectKey::generate()?;
        let url = self
            .bucket
            .create_multipart_upload(Some(&self.credentials), key.as_str())
            .sign(self.expiry());
        let reply = self.exchange_xml(OP, Method::POST, url, None).await?;
        if reply.status != 200 {
            return Err(Inner::unexpected(OP, &reply));
        }
        let bad = |source: Option<Cause>| reply.server_error(OP, source);
        let text = std::str::from_utf8(&reply.body).map_err(|error| bad(Some(Box::new(error))))?;
        if reply.truncated {
            return Err(bad(None));
        }
        let parsed = CreateMultipartUpload::parse_response(text)
            .map_err(|error| bad(Some(Box::new(error))))?;
        let id = UploadId::parse(parsed.upload_id()).map_err(|error| bad(Some(Box::new(error))))?;
        Ok(Upload { key, id })
    }

    // --- parts ---

    fn presign_part(&self, upload: &Upload, part: u16) -> Result<PartUrl, StoreError> {
        if !(1..=MAX_PARTS).contains(&part) {
            return Err(StoreError::InvalidPartNumber);
        }
        let url = self
            .bucket
            .upload_part(
                Some(&self.credentials),
                upload.key.as_str(),
                part,
                upload.id.expose(),
            )
            .sign(PART_URL_EXPIRY);
        Ok(PartUrl::new(url.to_string(), self.pin))
    }

    /// Sends one part from here: the same signed request a writer would be given, with the body.
    /// The object server's answer carries the part's entity tag, which the listing gives again at
    /// completion, so only the status is judged.
    async fn put_part(&self, upload: &Upload, part: u16, bytes: Vec<u8>) -> Result<(), StoreError> {
        const OP: &str = "store a part";
        if !(1..=MAX_PARTS).contains(&part) {
            return Err(StoreError::InvalidPartNumber);
        }
        if bytes.len() as u64 > self.tuning.max_object_bytes {
            return Err(StoreError::ObjectTooLarge);
        }
        let url = self
            .bucket
            .upload_part(
                Some(&self.credentials),
                upload.key.as_str(),
                part,
                upload.id.expose(),
            )
            .sign(self.expiry());
        let reply = self
            .exchange_status(OP, Method::PUT, url, Some(bytes))
            .await?;
        match reply.status {
            200 => Ok(()),
            404 if xml::error_code(&reply.body) == ErrorCode::NoSuchUpload => {
                Err(StoreError::NotFound)
            }
            _ => Err(Inner::unexpected(OP, &reply)),
        }
    }

    fn presign_get(&self, key: &ObjectKey) -> Result<GetUrl, StoreError> {
        let url = self
            .bucket
            .get_object(Some(&self.credentials), key.as_str())
            .sign(GET_URL_EXPIRY);
        Ok(GetUrl::new(url.to_string(), self.pin))
    }

    /// The parts of `upload` (paged), or that it is gone. The numbers are ascending, within
    /// 1 to 10000 and at most 10000 in all, or the listing is [`StoreError::PartsChanged`].
    async fn list_parts_raw(&self, upload: &Upload) -> Result<Listing<Vec<RawPart>>, StoreError> {
        const OP: &str = "list the parts";
        let mut parts: Vec<RawPart> = Vec::new();
        let mut marker: Option<u16> = None;
        for _ in 0..MAX_PAGES {
            let mut action = ListParts::new(
                &self.bucket,
                Some(&self.credentials),
                upload.key.as_str(),
                upload.id.expose(),
            );
            action.set_max_parts(self.tuning.page_size);
            if let Some(marker) = marker {
                action.set_part_number_marker(marker);
            }
            let url = action.sign(self.expiry());
            let reply = self.exchange_xml(OP, Method::GET, url, None).await?;
            match reply.status {
                200 => {}
                404 if xml::error_code(&reply.body) == ErrorCode::NoSuchUpload => {
                    return Ok(Listing::Gone);
                }
                _ => return Err(Inner::unexpected(OP, &reply)),
            }
            let bad = |source: Option<Cause>| reply.server_error(OP, source);
            if reply.truncated {
                return Err(bad(None));
            }
            let text =
                std::str::from_utf8(&reply.body).map_err(|error| bad(Some(Box::new(error))))?;
            let page =
                ListParts::parse_response(text).map_err(|error| bad(Some(Box::new(error))))?;
            for part in page.parts {
                let ascending = parts.last().is_none_or(|last| part.number > last.number);
                if !(1..=MAX_PARTS).contains(&part.number)
                    || !ascending
                    || parts.len() >= usize::from(MAX_PARTS)
                {
                    return Err(StoreError::PartsChanged { source: None });
                }
                parts.push(RawPart {
                    number: part.number,
                    size: part.size,
                    etag: part.etag,
                });
            }
            match page.next_part_number_marker {
                None => return Ok(Listing::Found(parts)),
                Some(next) => {
                    // The marker is the last part listed; one that does not move past the
                    // previous marker would repeat a page for ever.
                    if marker.is_some_and(|previous| next <= previous) {
                        return Err(StoreError::PartsChanged { source: None });
                    }
                    marker = Some(next);
                }
            }
        }
        Err(StoreError::Server {
            op: OP,
            status: 200,
            code: None,
            request_id: None,
            source: None,
        })
    }

    async fn list_parts(&self, upload: &Upload) -> Result<Vec<Part>, StoreError> {
        match self.list_parts_raw(upload).await? {
            Listing::Found(parts) => Ok(parts
                .into_iter()
                .map(|part| Part {
                    number: part.number,
                    size: part.size,
                })
                .collect()),
            Listing::Gone => {
                if self.head_object(&upload.key).await? {
                    Err(StoreError::AlreadyFinished)
                } else {
                    Err(StoreError::NotFound)
                }
            }
        }
    }

    /// Whether the object exists.
    async fn head_object(&self, key: &ObjectKey) -> Result<bool, StoreError> {
        const OP: &str = "look for the object";
        let url = self
            .bucket
            .head_object(Some(&self.credentials), key.as_str())
            .sign(self.expiry());
        let reply = self.exchange_status(OP, Method::HEAD, url, None).await?;
        match reply.status {
            200 => Ok(true),
            404 => Ok(false),
            _ => Err(Inner::unexpected(OP, &reply)),
        }
    }

    // --- complete ---

    /// The store's own checks of the listing (the module's second rule).
    fn check_parts(&self, parts: &[RawPart], length: u64) -> Result<(), StoreError> {
        if parts.is_empty() {
            return Err(StoreError::NoParts);
        }
        if parts.len() > usize::from(MAX_PARTS) {
            return Err(StoreError::PartsChanged { source: None });
        }
        for (index, part) in parts.iter().enumerate() {
            let expected = u16::try_from(index + 1).map_err(|error| StoreError::PartsChanged {
                source: Some(error),
            })?;
            if part.number != expected {
                return Err(StoreError::MissingPart { part: expected });
            }
        }
        for part in &parts[..parts.len() - 1] {
            if part.size < self.tuning.min_part_bytes {
                return Err(StoreError::PartTooSmall { part: part.number });
            }
        }
        let sum = parts
            .iter()
            .try_fold(0u64, |sum, part| sum.checked_add(part.size))
            .ok_or(StoreError::ObjectTooLarge)?;
        if sum != length {
            return Err(StoreError::PartsLengthMismatch { stored: sum });
        }
        if sum > self.tuning.max_object_bytes {
            return Err(StoreError::ObjectTooLarge);
        }
        Ok(())
    }

    async fn complete(
        &self,
        upload: &Upload,
        sha256: [u8; 32],
        length: u64,
    ) -> Result<(), StoreError> {
        let _guard = self.lock_key(&upload.key).await;
        let mut delays = self.tuning.complete_retry_delays.iter();
        loop {
            match self.list_parts_raw(upload).await? {
                Listing::Gone => {
                    // A retry: the upload was completed (or aborted) already.
                    if !self.head_object(&upload.key).await? {
                        return Err(StoreError::NotFound);
                    }
                }
                Listing::Found(parts) => {
                    self.check_parts(&parts, length)?;
                    match self.complete_request(upload, &parts).await {
                        Ok(true) => {}
                        Ok(false) => {
                            // The upload went away between the listing and the completion.
                            if !self.head_object(&upload.key).await? {
                                return Err(StoreError::NotFound);
                            }
                        }
                        Err(error) => match delays.next() {
                            // The bundled object server answers a passing failure of its own
                            // (on Windows, a file another handle holds) as a 500 `InternalError`
                            // (ADR-581): the whole step runs again, from the listing, since a
                            // completion is safe to repeat and the read-back checks the result.
                            Some(delay) if is_internal_error(&error) => {
                                if crate::health::may_log(
                                    &self.retry_logged,
                                    std::time::Instant::now(),
                                    RETRY_LOG_EVERY,
                                ) {
                                    tracing::warn!(
                                        error = %error,
                                        "the object store retries a completion"
                                    );
                                }
                                tokio::time::sleep(*delay).await;
                                continue;
                            }
                            _ => return Err(error),
                        },
                    }
                }
            }
            return self.verify(&upload.key, sha256, length).await;
        }
    }

    /// Sends CompleteMultipartUpload; `false` if the upload is gone.
    async fn complete_request(
        &self,
        upload: &Upload,
        parts: &[RawPart],
    ) -> Result<bool, StoreError> {
        const OP: &str = "complete the upload";
        let action = CompleteMultipartUpload::new(
            &self.bucket,
            Some(&self.credentials),
            upload.key.as_str(),
            upload.id.expose(),
            parts.iter().map(|part| part.etag.as_str()),
        );
        let url = action.sign(self.expiry());
        let body = action.body();
        let reply = self
            .exchange_xml(OP, Method::POST, url, Some(body.into_bytes()))
            .await?;
        match reply.status {
            200 => {
                // The object server may answer 200 and then report a failure in the body.
                let text = std::str::from_utf8(&reply.body)
                    .ok()
                    .filter(|_| !reply.truncated);
                if text.is_some_and(|text| CompleteMultipartUploadResponse::parse(text).is_ok()) {
                    Ok(true)
                } else if xml::error_code(&reply.body) == ErrorCode::InvalidPart {
                    Err(StoreError::PartsChanged { source: None })
                } else {
                    Err(reply.server_error(OP, None))
                }
            }
            404 if xml::error_code(&reply.body) == ErrorCode::NoSuchUpload => Ok(false),
            400 if xml::error_code(&reply.body) == ErrorCode::InvalidPart => {
                Err(StoreError::PartsChanged { source: None })
            }
            _ => Err(Inner::unexpected(OP, &reply)),
        }
    }

    /// Reads the object back and compares it with `length` and `sha256`; a mismatch deletes it
    /// and is answered once the delete has succeeded. The key's lock is held by the caller.
    async fn verify(
        &self,
        key: &ObjectKey,
        sha256: [u8; 32],
        length: u64,
    ) -> Result<(), StoreError> {
        let mismatch = {
            let body = self.get(key).await?;
            let mut reader = body.reader;
            if body.length != length {
                Some(StoreError::LengthMismatch {
                    stored: body.length,
                })
            } else {
                let mut hasher = Sha256::new();
                let mut seen = 0u64;
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    let n = reader
                        .read(&mut buf)
                        .await
                        .map_err(|error| StoreError::Io {
                            op: "read the object back",
                            kind: error.kind(),
                            source: Some(Box::new(error)),
                        })?;
                    if n == 0 {
                        break;
                    }
                    seen += n as u64;
                    if seen > length {
                        break;
                    }
                    hasher.update(&buf[..n]);
                }
                if seen != length {
                    Some(StoreError::LengthMismatch { stored: seen })
                } else if hasher.finalize().as_slice() != sha256 {
                    Some(StoreError::HashMismatch)
                } else {
                    None
                }
            }
        };
        match mismatch {
            None => Ok(()),
            Some(error) => {
                self.delete_locked(key).await?;
                Err(error)
            }
        }
    }

    // --- get ---

    async fn get(&self, key: &ObjectKey) -> Result<ObjectBody, StoreError> {
        const OP: &str = "read the object";
        let url = self
            .bucket
            .get_object(Some(&self.credentials), key.as_str())
            .sign(self.expiry());
        let sending = self.client.send(OP, Method::GET, &url, None);
        let response = tokio::time::timeout(self.tuning.request_timeout, sending)
            .await
            .map_err(|error| StoreError::Io {
                op: OP,
                kind: std::io::ErrorKind::TimedOut,
                source: Some(Box::new(error)),
            })??;
        match response.status {
            200 => {}
            404 => {
                let request_id = response.request_id();
                let read = tokio::time::timeout(
                    self.tuning.request_timeout,
                    response.collect(self.tuning.max_error_bytes),
                )
                .await;
                return match read {
                    Ok(Ok((body, _))) if xml::error_code(&body) == ErrorCode::NoSuchKey => {
                        Err(StoreError::NotFound)
                    }
                    Ok(Ok((body, truncated))) => Err(Reply {
                        status: 404,
                        body,
                        truncated,
                        request_id,
                    }
                    .server_error(OP, None)),
                    Ok(Err(error)) => Err(error),
                    Err(error) => Err(StoreError::Io {
                        op: OP,
                        kind: std::io::ErrorKind::TimedOut,
                        source: Some(Box::new(error)),
                    }),
                };
            }
            status => {
                let request_id = response.request_id();
                let read = tokio::time::timeout(
                    self.tuning.request_timeout,
                    response.collect(self.tuning.max_error_bytes),
                )
                .await;
                // The status is the failure: a body that cannot be read leaves the code out and
                // becomes the error's cause.
                let ((body, truncated), cause) = match read {
                    Ok(Ok(read)) => (read, None),
                    Ok(Err(error)) => ((Vec::new(), false), Some(Box::new(error) as Cause)),
                    Err(error) => ((Vec::new(), false), Some(Box::new(error) as Cause)),
                };
                let reply = Reply {
                    status,
                    body,
                    truncated,
                    request_id,
                };
                return Err(match reply.status {
                    401 | 403 => StoreError::Refused {
                        op: OP,
                        source: cause,
                    },
                    _ => reply.server_error(OP, cause),
                });
            }
        }
        let length = response
            .content_length()
            .ok_or_else(|| StoreError::Server {
                op: OP,
                status: 200,
                code: None,
                request_id: response.request_id(),
                source: None,
            })?;
        Ok(ObjectBody {
            length,
            reader: Box::pin(response.into_reader(self.tuning.read_idle_timeout)),
        })
    }

    // --- delete ---

    async fn delete(&self, key: &ObjectKey) -> Result<(), StoreError> {
        let _guard = self.lock_key(key).await;
        self.delete_locked(key).await
    }

    /// The delete order of the module's documentation, with the key's lock held by the caller.
    async fn delete_locked(&self, key: &ObjectKey) -> Result<(), StoreError> {
        for _ in 0..DELETE_ROUNDS {
            let (listed, _) = self.list_uploads_raw(Some(key.as_str())).await?;
            let mine: Vec<ListedUpload> = listed
                .into_iter()
                .filter(|upload| upload.key == *key)
                .collect();
            if mine.is_empty() {
                break;
            }
            for upload in mine {
                self.abort(key, &upload.id).await?;
            }
        }
        self.delete_object(key).await
    }

    async fn abort(&self, key: &ObjectKey, id: &UploadId) -> Result<(), StoreError> {
        const OP: &str = "abort an upload";
        let url = self
            .bucket
            .abort_multipart_upload(Some(&self.credentials), key.as_str(), id.expose())
            .sign(self.expiry());
        let reply = self.exchange_status(OP, Method::DELETE, url, None).await?;
        match reply.status {
            200 | 204 => Ok(()),
            404 if xml::error_code(&reply.body) == ErrorCode::NoSuchUpload => Ok(()),
            _ => Err(Inner::unexpected(OP, &reply)),
        }
    }

    async fn delete_object(&self, key: &ObjectKey) -> Result<(), StoreError> {
        const OP: &str = "delete the object";
        let url = self
            .bucket
            .delete_object(Some(&self.credentials), key.as_str())
            .sign(self.expiry());
        let reply = self.exchange_status(OP, Method::DELETE, url, None).await?;
        match reply.status {
            200 | 204 => Ok(()),
            404 if xml::error_code(&reply.body) == ErrorCode::NoSuchKey => Ok(()),
            _ => Err(Inner::unexpected(OP, &reply)),
        }
    }

    // --- uploads ---

    /// ListMultipartUploads, paged, with the request built by hand (rusty-s3 has no action for
    /// it): the signed query is `key-marker`, `max-uploads`, `prefix`, `upload-id-marker` and
    /// `uploads`, in that order, which is sorted by name.
    async fn list_uploads(&self, prefix: Option<&str>) -> Result<UnfinishedUploads, StoreError> {
        let (listed, mut skipped) = self.list_uploads_raw(prefix).await?;
        let mut uploads = Vec::new();
        for upload in listed {
            match upload.initiated {
                Some(initiated) => uploads.push(UnfinishedUpload {
                    key: upload.key,
                    id: upload.id,
                    initiated,
                }),
                None => skipped += 1,
            }
        }
        Ok(UnfinishedUploads { uploads, skipped })
    }

    /// The listing as the object server gives it: every upload whose key and ID this store could
    /// have issued, with its start time if that reads, and the count of the others. The delete
    /// goes by key and ID only, so an upload with an unreadable time is still aborted.
    async fn list_uploads_raw(
        &self,
        prefix: Option<&str>,
    ) -> Result<(Vec<ListedUpload>, usize), StoreError> {
        const OP: &str = "list the uploads";
        let max_uploads = self.tuning.page_size.to_string();
        let mut found = Vec::new();
        let mut skipped = 0usize;
        let mut markers: Option<(String, String)> = None;
        for _ in 0..MAX_PAGES {
            let mut query: Vec<(&str, &str)> = Vec::new();
            if let Some((key, _)) = &markers {
                query.push(("key-marker", key));
            }
            query.push(("max-uploads", &max_uploads));
            if let Some(prefix) = prefix {
                query.push(("prefix", prefix));
            }
            if let Some((_, id)) = &markers
                && !id.is_empty()
            {
                query.push(("upload-id-marker", id));
            }
            query.push(("uploads", ""));
            let url = rusty_s3::signing::sign(
                &Timestamp::now(),
                rusty_s3::Method::Get,
                self.bucket.base_url().clone(),
                self.credentials.key(),
                self.credentials.secret(),
                None,
                REGION,
                self.expiry().as_secs(),
                query.iter().copied(),
                std::iter::empty::<(&str, &str)>(),
            );
            let reply = self.exchange_xml(OP, Method::GET, url, None).await?;
            if reply.status != 200 {
                return Err(Inner::unexpected(OP, &reply));
            }
            let bad = |source: Option<Cause>| reply.server_error(OP, source);
            if reply.truncated {
                return Err(bad(None));
            }
            let text =
                std::str::from_utf8(&reply.body).map_err(|error| bad(Some(Box::new(error))))?;
            let page = xml::parse_uploads(text).ok_or_else(|| bad(None))?;
            for entry in page.uploads {
                // A start time that does not parse, or that the system clock cannot hold, did
                // not read.
                let initiated = entry
                    .initiated
                    .parse::<Timestamp>()
                    .ok()
                    .and_then(|time| std::time::SystemTime::try_from(time).ok());
                let key = ObjectKey::parse(&entry.key).ok();
                let id = UploadId::parse(&entry.upload_id).ok();
                match (key, id) {
                    (Some(key), Some(id)) => found.push(ListedUpload { key, id, initiated }),
                    _ => skipped += 1,
                }
            }
            if !page.is_truncated {
                return Ok((found, skipped));
            }
            let next_key = page.next_key_marker.filter(|key| !key.is_empty());
            let next_id = page.next_upload_id_marker.unwrap_or_default();
            let Some(next_key) = next_key else {
                return Err(bad(None));
            };
            if next_key.len() > MAX_MARKER_LEN || next_id.len() > MAX_UPLOAD_ID_LEN {
                return Err(bad(None));
            }
            let next = (next_key, next_id);
            // A marker that does not move would repeat a page for ever.
            if markers.as_ref() == Some(&next) {
                return Err(bad(None));
            }
            markers = Some(next);
        }
        // No one answer is at fault: every page was read.
        Err(StoreError::Server {
            op: OP,
            status: 200,
            code: None,
            request_id: None,
            source: None,
        })
    }
}

/// Whether a failed attempt at the bucket may succeed when repeated: a connection that failed, a
/// request that timed out, a server that is not up yet.
fn is_transient(error: &StoreError) -> bool {
    matches!(error, StoreError::Io { .. } | StoreError::Untrusted { .. })
        || matches!(error, StoreError::Server { status, .. } if *status >= 500)
}

impl MultipartStore for S3Store {
    fn begin(&self) -> StoreFuture<'_, Upload> {
        Box::pin(self.inner.begin())
    }

    fn presign_part(&self, upload: &Upload, part: u16) -> Result<PartUrl, StoreError> {
        self.inner.presign_part(upload, part)
    }

    fn put_part<'a>(
        &'a self,
        upload: &'a Upload,
        part: u16,
        bytes: Vec<u8>,
    ) -> StoreFuture<'a, ()> {
        Box::pin(self.inner.put_part(upload, part, bytes))
    }

    fn presign_get(&self, key: &ObjectKey) -> Result<GetUrl, StoreError> {
        self.inner.presign_get(key)
    }

    fn list_parts<'a>(&'a self, upload: &'a Upload) -> StoreFuture<'a, Vec<Part>> {
        Box::pin(self.inner.list_parts(upload))
    }

    fn complete<'a>(
        &'a self,
        upload: &'a Upload,
        sha256: [u8; 32],
        length: u64,
    ) -> StoreFuture<'a, ()> {
        Box::pin(self.inner.complete(upload, sha256, length))
    }

    fn get<'a>(&'a self, key: &'a ObjectKey) -> StoreFuture<'a, ObjectBody> {
        Box::pin(self.inner.get(key))
    }

    fn delete<'a>(&'a self, key: &'a ObjectKey) -> StoreFuture<'a, ()> {
        Box::pin(self.inner.delete(key))
    }

    fn list_unfinished(&self) -> StoreFuture<'_, UnfinishedUploads> {
        Box::pin(self.inner.list_uploads(None))
    }
}

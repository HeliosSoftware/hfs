//! Concrete HTTP implementation of [`SubmitInputFetcher`].
//!
//! Lives in `helios-rest` (which already depends on `reqwest`) rather than
//! `helios-persistence`, keeping the persistence crate free of an HTTP client.
//! Fetches the remote Bulk Export Manifest and its NDJSON files, applying
//! provider-supplied request headers, `gzip`, and — when files require an access
//! token — a read-scoped bearer obtained via an optional [`FileTokenProvider`].
//! Every request URL is handed to the provider as the token's destination, so
//! the provider's origin policy decides whether a bearer travels there at all;
//! a refusal fails the request with the provider's reason.
//!
//! # Destinations
//!
//! Every URL the fetcher requests comes from the submitter: the `manifestUrl`
//! and `oauthMetadataUrl` of the kick-off, and the output URLs of the manifest
//! fetched there. With `HFS_BULK_SUBMIT_TRUSTED_PROVIDERS` set, a request is
//! sent only to a listed origin, redirects included, and the failure messages
//! the submitter reads in the manifest's `error` artifact carry the detail:
//! the HTTP status, the transport error, or what was wrong with the body
//! (a manifest that does not parse, a file that is not the JWE its key
//! promises, a body above its ceiling). Unset, any public origin is accepted
//! (a loopback, private or link-local address only with
//! `HFS_BULK_SUBMIT_ALLOW_PRIVATE_NETWORKS`, see [`crate::bulk_submit_egress`]),
//! and those messages say only that the fetch failed: the detail of a request
//! HFS made on the submitter's behalf goes to the log at `warn`, so
//! `$bulk-submit` cannot be used to map what the network around HFS answers.
//!
//! NDJSON bodies are streamed to the ingestion engine rather than buffered, so a
//! manifest referencing multi-gigabyte files costs a fixed amount of memory per
//! concurrent fetch. The one exception is `fileEncryptionKey` (JWE) files, whose
//! format forces whole-body buffering — see [`HttpSubmitInputFetcher::open_file_stream`].
//! What those files hold together is bounded process-wide: see
//! [`HttpSubmitInputFetcher::with_encrypted_memory_budget`].
//!
//! When the submission carries a `fileEncryptionKey`, the manifest and every
//! file are decrypted with the [`crate::jwe`] module (built unconditionally).
//!
//! # Broken bodies (#1127)
//!
//! A file body that breaks mid-stream (connection reset, read timeout) is
//! resumed rather than abandoned: the fetcher counts the bytes it has handed
//! on and re-requests the rest with `Range: bytes=<consumed>-`, guarded by
//! `If-Range` when the first response carried a strong `ETag` or a
//! `Last-Modified`, so a file that changed in between is never spliced. A
//! server that ignores `Range` answers `200` with the whole file (and the
//! same validator), and the already-delivered prefix is skipped. A body that
//! ends cleanly short of the file's length (a short `206`, a resent file
//! shorter than the offset) is resumed the same way. Resumes are bounded
//! ([`MAX_BODY_RETRIES`] consecutive failures without progress, exponential
//! back-off); past that, or when the file
//! cannot be resumed safely, the read fails with the whole error chain, and
//! every attempt is logged at `warn`. JWE files, buffered whole, are
//! re-fetched whole instead.
//!
//! # Slow bodies (#2773)
//!
//! The idle read timeout resets on every chunk, and a resume budget is only
//! spent by a body that fails, so neither ends a body that keeps arriving a
//! little at a time. A streamed file is therefore held to a minimum average
//! rate: the wire bytes received over each
//! `HFS_BULK_SUBMIT_MIN_STREAM_WINDOW` seconds spent waiting on the origin
//! must reach `HFS_BULK_SUBMIT_MIN_STREAM_BYTES_PER_SEC`, or the read fails
//! and the file is not requested again. Only time spent waiting on the origin
//! counts (reads, resume back-offs and re-requests), so an ingest that reads
//! slowly does not fail an origin that sends quickly.
//!
//! The floor bounds the rate, not the time: a body that stays just above it
//! and never ends is not stopped here. The submit worker's opt-in ceiling on
//! one run of a manifest (`HFS_BULK_SUBMIT_MAX_MANIFEST_SECS`, #3529) bounds
//! that.
//!
//! Every URL that reaches an error message or a log line goes through
//! [`redact_url`]: a presigned input URL carries its signature in the query
//! string, and those messages end up in the manifest's `error` artifact.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::{Stream, StreamExt};
use helios_persistence::core::bulk_submit_input::{
    OpenedFile, error_chain, is_refused_outbound_header, redact_url,
};
use helios_persistence::core::{
    FileTokenError, FileTokenProvider, RemoteManifest, SubmitInputFetcher,
};
use helios_persistence::error::{BackendError, StorageError, StorageResult};
use helios_persistence::tenant::TenantId;
use reqwest::header::{self, HeaderMap};
use serde_json::Value;
use tokio::io::AsyncBufRead;
use tokio::sync::Semaphore;
use tokio_util::io::StreamReader;

use crate::bulk_submit_oauth::{MAX_REDIRECTS, TrustedProviders, redirect_target};
use crate::jwe::{self, DecryptionKeys, PrivateKey};

/// The default `fileEncryptionKey.coding` code (submit spec: "If omitted,
/// defaults to a system of `…/file-encryption-type` and code of `jwe`").
const FILE_ENCRYPTION_TYPE_JWE: &str = "jwe";

/// How long establishing a connection to the provider may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether a `fileRequestHeader` name is refused on a kick-off and skipped
/// on a stored submission: every name [`is_refused_outbound_header`] refuses
/// (`Host`, the framing, hop-by-hop, forwarding and rewrite headers), plus
/// `Range`, `If-Range` and `Accept-Encoding`, which are the fetcher's own
/// resume and framing logic. Credentials (`Authorization`) stay allowed:
/// carrying them is what the parameter is for.
pub fn is_refused_file_request_header(name: &str) -> bool {
    let name = name.trim().replace('_', "-");
    is_refused_outbound_header(&name)
        || name.eq_ignore_ascii_case("range")
        || name.eq_ignore_ascii_case("if-range")
        || name.eq_ignore_ascii_case("accept-encoding")
}

/// Default idle time allowed between two reads of a response before the read
/// fails (`HFS_BULK_SUBMIT_FETCH_READ_TIMEOUT`). A stalled body then surfaces
/// as a body error and is resumed like a reset connection.
pub const DEFAULT_FETCH_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Default ceiling on a manifest body, decoded (`HFS_BULK_SUBMIT_MAX_MANIFEST_BYTES`).
pub const DEFAULT_MAX_MANIFEST_BYTES: u64 = 64 * 1024 * 1024;

/// Default ceiling on a JWE-encrypted file, which is buffered whole, decoded
/// (`HFS_BULK_SUBMIT_MAX_ENCRYPTED_FILE_BYTES`).
pub const DEFAULT_MAX_ENCRYPTED_FILE_BYTES: u64 = 1024 * 1024 * 1024;

/// How many times its own size a JWE-encrypted file is charged against the
/// encrypted-file memory budget while it is downloaded and decrypted. The
/// compact body, its base64-decoded ciphertext and the plaintext are held at
/// once, in buffers that grow by doubling: about 3.6 times the file, measured.
pub const ENCRYPTED_FILE_MEMORY_MULTIPLE: u64 = 4;

/// Bytes one permit of the encrypted-file memory budget stands for.
const MEMORY_BUDGET_UNIT_BYTES: u64 = 4096;

/// Bytes of body by which the charge of an encrypted file of undeclared
/// length is raised as the body arrives (#3541).
const ENCRYPTED_FILE_GROWTH_STEP_BYTES: u64 = 64 * 1024;

/// The setting that raises the ceiling on an encrypted file body.
const ENCRYPTED_FILE_CEILING_SETTING: &str = "HFS_BULK_SUBMIT_MAX_ENCRYPTED_FILE_BYTES";

/// The process-wide allowance of memory for JWE-encrypted input files
/// (`HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_BUDGET_BYTES`), counted in permits of
/// [`MEMORY_BUDGET_UNIT_BYTES`]. One fetcher serves every worker of the
/// process, so what the files in flight hold together stays under the budget
/// whatever the worker and file concurrency.
struct MemoryBudget {
    semaphore: Arc<Semaphore>,
    total: u32,
}

impl MemoryBudget {
    fn new(bytes: u64) -> Self {
        let most = u32::try_from(Semaphore::MAX_PERMITS).unwrap_or(u32::MAX);
        let total = Self::units(bytes).clamp(1, most);
        Self {
            semaphore: Arc::new(Semaphore::new(total as usize)),
            total,
        }
    }

    /// The permits that cover `bytes`, rounded up.
    fn units(bytes: u64) -> u32 {
        u32::try_from(bytes.div_ceil(MEMORY_BUDGET_UNIT_BYTES)).unwrap_or(u32::MAX)
    }

    fn reservation(&self, units: u32) -> MemoryReservation {
        MemoryReservation {
            semaphore: Arc::clone(&self.semaphore),
            units,
        }
    }

    /// Takes `units` when they are free now.
    fn try_reserve(&self, units: u32) -> Option<MemoryReservation> {
        self.semaphore.try_acquire_many(units).ok()?.forget();
        Some(self.reservation(units))
    }

    /// Takes `units`, waiting in arrival order for other files to release
    /// theirs.
    async fn reserve(&self, units: u32) -> MemoryReservation {
        self.semaphore
            .acquire_many(units)
            .await
            .expect("the encrypted-file memory budget is never closed")
            .forget();
        self.reservation(units)
    }
}

/// A share of the [`MemoryBudget`], returned to it on drop.
struct MemoryReservation {
    semaphore: Arc<Semaphore>,
    units: u32,
}

impl MemoryReservation {
    /// Raises the share to `units` when the difference is free now. A share
    /// already that large is left as it is.
    fn try_grow(&mut self, units: u32) -> bool {
        if units <= self.units {
            return true;
        }
        match self.semaphore.try_acquire_many(units - self.units) {
            Ok(permit) => {
                permit.forget();
                self.units = units;
                true
            }
            Err(_) => false,
        }
    }

    /// Returns everything above `units` to the budget.
    fn shrink_to(&mut self, units: u32) {
        if units < self.units {
            self.semaphore.add_permits((self.units - units) as usize);
            self.units = units;
        }
    }
}

impl Drop for MemoryReservation {
    fn drop(&mut self) {
        self.semaphore.add_permits(self.units as usize);
    }
}

/// A decrypted file together with the share of the memory budget that covers
/// it, so the share is released when the reader over the bytes is dropped.
struct ReservedBytes {
    bytes: Vec<u8>,
    _reservation: Option<MemoryReservation>,
}

impl AsRef<[u8]> for ReservedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// What one attempt to download an encrypted file whole came to.
enum WholeFile {
    /// The body, with the memory budget holding its charge.
    Ready(Vec<u8>),
    /// No body is kept and no share is held: this many permits of the memory
    /// budget are needed first and were not free.
    NeedsBudget(u32),
}

/// What reading one response body under the memory budget came to.
enum ChargedBody {
    /// The whole body, covered by the reservation.
    Whole(Vec<u8>),
    /// The next step of the charge was not free: what had arrived was
    /// dropped, the share released, and this many permits are needed.
    NeedsBudget(u32),
    /// The transfer broke; the cause, as [`error_chain`] renders it.
    Broken(String),
}

/// Default wall-clock budget for downloading one JWE-encrypted file
/// (`HFS_BULK_SUBMIT_ENCRYPTED_FILE_FETCH_TIMEOUT`).
pub const DEFAULT_ENCRYPTED_FILE_FETCH_TIMEOUT: Duration = Duration::from_secs(600);

/// Default time one JWE-encrypted file may wait for the encrypted-file memory
/// budget (`HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_WAIT_TIMEOUT`): as long as the
/// file ahead of it may take to download.
pub const DEFAULT_ENCRYPTED_MEMORY_WAIT_TIMEOUT: Duration = Duration::from_secs(600);

/// Default floor on the average rate of a streamed file, in wire bytes per
/// second (`HFS_BULK_SUBMIT_MIN_STREAM_BYTES_PER_SEC`).
pub const DEFAULT_MIN_STREAM_BYTES_PER_SEC: u64 = 1024;

/// Default time spent waiting on the origin over which the rate of a streamed
/// file is averaged (`HFS_BULK_SUBMIT_MIN_STREAM_WINDOW`).
pub const DEFAULT_MIN_STREAM_WINDOW: Duration = Duration::from_secs(120);

/// How many times one file may be re-requested after its transfer broke.
pub const MAX_BODY_RETRIES: u32 = 3;

/// Delay before the first re-request; each further one doubles it (1 s, 2 s, 4 s).
const FIRST_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Bounds on re-requesting a file whose transfer broke.
#[derive(Debug, Clone, Copy)]
struct RetryPolicy {
    max_retries: u32,
    first_delay: Duration,
}

impl RetryPolicy {
    /// Delay before retry number `attempt` (1-based).
    fn delay(&self, attempt: u32) -> Duration {
        self.first_delay
            .saturating_mul(1u32 << attempt.saturating_sub(1).min(16))
    }
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: MAX_BODY_RETRIES,
            first_delay: FIRST_RETRY_DELAY,
        }
    }
}

/// The slowest a streamed file may arrive: `bytes_per_sec` on average over
/// each `window` spent waiting on the origin. A zero rate sets no floor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MinStreamRate {
    bytes_per_sec: u64,
    window: Duration,
}

impl Default for MinStreamRate {
    fn default() -> Self {
        Self {
            bytes_per_sec: DEFAULT_MIN_STREAM_BYTES_PER_SEC,
            window: DEFAULT_MIN_STREAM_WINDOW,
        }
    }
}

/// A window that averaged below the floor: what arrived, and in how long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BelowFloor {
    received: u64,
    waited: Duration,
}

/// Holds a body to a [`MinStreamRate`]. It is told how long each wait on the
/// origin took and how many wire bytes the wait produced; time the reader
/// spends elsewhere is never reported to it. Each time the reported waits add
/// up to a window, the bytes of that window are compared with the floor and
/// the window starts again, so a fast start buys no credit for a later crawl.
#[derive(Debug)]
struct RateMeter {
    floor: MinStreamRate,
    waited: Duration,
    received: u64,
}

impl RateMeter {
    fn new(floor: MinStreamRate) -> Self {
        Self {
            floor,
            waited: Duration::ZERO,
            received: 0,
        }
    }

    /// Adds one wait on the origin and the bytes it produced.
    fn record(&mut self, waited: Duration, bytes: u64) -> Result<(), BelowFloor> {
        if self.floor.bytes_per_sec == 0 || self.floor.window.is_zero() {
            return Ok(());
        }
        self.waited = self.waited.saturating_add(waited);
        self.received = self.received.saturating_add(bytes);
        if self.waited < self.floor.window {
            return Ok(());
        }
        let required = u128::from(self.floor.bytes_per_sec) * self.waited.as_millis() / 1000;
        let window = BelowFloor {
            received: self.received,
            waited: self.waited,
        };
        self.waited = Duration::ZERO;
        self.received = 0;
        if u128::from(window.received) < required {
            return Err(window);
        }
        Ok(())
    }
}

/// Fetches submit input over HTTP(S) using `reqwest`.
pub struct HttpSubmitInputFetcher {
    /// Decodes `gzip` transparently: manifests and JWE files, read whole.
    client: reqwest::Client,
    /// No transparent decoding: streamed NDJSON bodies, whose wire offset a
    /// `Range` resume needs, and `HEAD` size probes, which must see the
    /// identity `Content-Length`.
    stream_client: reqwest::Client,
    /// [`Self::client`] and [`Self::stream_client`] following no redirect,
    /// for a request that carries a token: its redirects are followed by
    /// [`FileRequest::send_as`], which asks the token source again for each
    /// same-origin hop (#3733).
    token_client: reqwest::Client,
    token_stream_client: reqwest::Client,
    /// Optional token source for `requiresAccessToken=true` provider files.
    token_provider: Option<Arc<dyn FileTokenProvider>>,
    /// Read scope requested for the outbound file-retrieval token (e.g. `system/*.rs`).
    outbound_scope: String,
    /// Local private keys used when `fileEncryptionKey.value` (or a file's JWE)
    /// addresses HFS asymmetrically — `RSA-OAEP*` / `ECDH-ES*`.
    decryption_keys: Vec<PrivateKey>,
    retry: RetryPolicy,
    read_timeout: Duration,
    /// The origins the fetcher may request at all; empty permits every origin.
    trusted_providers: TrustedProviders,
    /// Ceiling on a manifest body; the manifest is read whole.
    max_manifest_bytes: u64,
    /// Ceiling on a JWE file body; encrypted files are read whole.
    max_encrypted_file_bytes: u64,
    /// Wall-clock budget for reading one JWE file whole, retries included.
    encrypted_file_fetch_timeout: Duration,
    /// Floor on the average rate of a streamed file.
    min_stream_rate: MinStreamRate,
    /// Memory the JWE files in flight may hold together.
    memory_budget: MemoryBudget,
    /// Whether the budget was set rather than derived from the file ceiling.
    memory_budget_is_set: bool,
    /// How long one JWE file may wait for the memory budget, all its waits
    /// together.
    encrypted_memory_wait_timeout: Duration,
}

/// The clients of a fetcher: decoding and non-decoding, each following
/// redirects or not.
struct Clients {
    client: reqwest::Client,
    stream_client: reqwest::Client,
    token_client: reqwest::Client,
    token_stream_client: reqwest::Client,
}

/// Builds the decoding and the non-decoding client with the same timeouts,
/// on [`TrustedProviders::client_builder`]: with trusted providers listed a
/// redirect is followed only to a listed origin, and without them neither a
/// redirect nor a resolved name reaches a private address. Each has a twin
/// that follows no redirect, for requests that carry a token.
fn build_clients(read_timeout: Duration, trusted_providers: &TrustedProviders) -> Clients {
    let base = || {
        trusted_providers
            .client_builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(read_timeout)
    };
    // `Client::new()` panics the same way when the TLS backend cannot start.
    let client = base()
        .build()
        .expect("bulk-submit HTTP client configuration is valid");
    let stream_client = base()
        .no_gzip()
        .build()
        .expect("bulk-submit HTTP client configuration is valid");
    let token_client = base()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("bulk-submit HTTP client configuration is valid");
    let token_stream_client = base()
        .no_gzip()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("bulk-submit HTTP client configuration is valid");
    Clients {
        client,
        stream_client,
        token_client,
        token_stream_client,
    }
}

impl HttpSubmitInputFetcher {
    /// Creates a fetcher with the given optional outbound token provider and scope.
    pub fn new(token_provider: Option<Arc<dyn FileTokenProvider>>, outbound_scope: String) -> Self {
        let trusted_providers = TrustedProviders::default();
        let Clients {
            client,
            stream_client,
            token_client,
            token_stream_client,
        } = build_clients(DEFAULT_FETCH_READ_TIMEOUT, &trusted_providers);
        Self {
            client,
            stream_client,
            token_client,
            token_stream_client,
            token_provider,
            outbound_scope,
            decryption_keys: Vec::new(),
            retry: RetryPolicy::default(),
            read_timeout: DEFAULT_FETCH_READ_TIMEOUT,
            trusted_providers,
            max_manifest_bytes: DEFAULT_MAX_MANIFEST_BYTES,
            max_encrypted_file_bytes: DEFAULT_MAX_ENCRYPTED_FILE_BYTES,
            encrypted_file_fetch_timeout: DEFAULT_ENCRYPTED_FILE_FETCH_TIMEOUT,
            min_stream_rate: MinStreamRate::default(),
            memory_budget: MemoryBudget::new(default_encrypted_memory_budget(
                DEFAULT_MAX_ENCRYPTED_FILE_BYTES,
            )),
            memory_budget_is_set: false,
            encrypted_memory_wait_timeout: DEFAULT_ENCRYPTED_MEMORY_WAIT_TIMEOUT,
        }
    }

    /// Sets the idle time allowed between two reads of a response
    /// (`HFS_BULK_SUBMIT_FETCH_READ_TIMEOUT`); the default is
    /// [`DEFAULT_FETCH_READ_TIMEOUT`].
    pub fn with_read_timeout(mut self, read_timeout: Duration) -> Self {
        self.read_timeout = read_timeout;
        self.rebuild_clients();
        self
    }

    fn rebuild_clients(&mut self) {
        let clients = build_clients(self.read_timeout, &self.trusted_providers);
        self.client = clients.client;
        self.stream_client = clients.stream_client;
        self.token_client = clients.token_client;
        self.token_stream_client = clients.token_stream_client;
    }

    /// Shortens the retry schedule so tests do not sleep for seconds.
    #[cfg(test)]
    fn with_retry_policy(mut self, max_retries: u32, first_delay: Duration) -> Self {
        self.retry = RetryPolicy {
            max_retries,
            first_delay,
        };
        self
    }

    /// Adds the private keys used to unwrap asymmetrically addressed JWEs
    /// (`HFS_BULK_SUBMIT_DECRYPTION_KEY`).
    pub fn with_decryption_keys(mut self, keys: Vec<PrivateKey>) -> Self {
        self.decryption_keys = keys;
        self
    }

    /// Confines every request, redirects included, to the listed origins
    /// (`HFS_BULK_SUBMIT_TRUSTED_PROVIDERS`), and lets the failure messages
    /// the submitter reads carry the HTTP status, transport error or body
    /// detail, which without a list stay in the log.
    pub fn with_trusted_providers(mut self, trusted_providers: TrustedProviders) -> Self {
        self.trusted_providers = trusted_providers;
        self.rebuild_clients();
        self
    }

    /// Whether the submitter may read the status, transport or body detail of
    /// a failed request: only when the operator chose the origins.
    fn detail_to_submitter(&self) -> bool {
        !self.trusted_providers.is_empty()
    }

    /// Refuses a URL outside the trusted providers or a literal private
    /// address, before anything else is done for the request. The refusal
    /// says why: the submitter wrote the address or the origin. A name that
    /// resolves to a private address is refused by [`refuse_inward_name`].
    fn check_source(&self, url: &str) -> StorageResult<()> {
        match self.trusted_providers.refusal(url) {
            None => Ok(()),
            Some(reason) => Err(Self::err(format!("{} {reason}", redact_url(url)))),
        }
    }

    /// The error for a request that failed, worded for the submitter.
    fn failure(&self, shown: &str, detail: String) -> StorageError {
        Self::err(submitter_text(self.detail_to_submitter(), shown, detail))
    }

    /// Ceilings, in decoded bytes, on the two bodies the fetcher buffers
    /// whole: the manifest (`HFS_BULK_SUBMIT_MAX_MANIFEST_BYTES`) and a
    /// JWE-encrypted file (`HFS_BULK_SUBMIT_MAX_ENCRYPTED_FILE_BYTES`). A body
    /// that passes its ceiling fails as soon as it does, not after it has
    /// been buffered.
    pub fn with_body_limits(
        mut self,
        max_manifest_bytes: u64,
        max_encrypted_file_bytes: u64,
    ) -> Self {
        self.max_manifest_bytes = max_manifest_bytes;
        self.max_encrypted_file_bytes = max_encrypted_file_bytes;
        if !self.memory_budget_is_set {
            self.memory_budget =
                MemoryBudget::new(default_encrypted_memory_budget(max_encrypted_file_bytes));
        }
        self
    }

    /// The memory, in bytes, that the JWE-encrypted files in flight may hold
    /// together across every worker of the process
    /// (`HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_BUDGET_BYTES`). A file is charged
    /// [`ENCRYPTED_FILE_MEMORY_MULTIPLE`] times its declared length before
    /// its body is read. A body of undeclared length (a `gzip` transfer, a
    /// chunked one) is charged that multiple of what has arrived, a step at
    /// a time as it is read (#3541); a payload that may inflate (a `zip`
    /// JWE) is charged that multiple of the file ceiling once it is
    /// downloaded. A file keeps the size of its plaintext until its reader
    /// is dropped. A file waits for the others, holding nothing, when its
    /// charge is not free, and fails when the charge is above the whole
    /// budget. Without this call the budget is
    /// [`default_encrypted_memory_budget`] of the file ceiling.
    pub fn with_encrypted_memory_budget(mut self, bytes: u64) -> Self {
        self.memory_budget = MemoryBudget::new(bytes);
        self.memory_budget_is_set = true;
        self
    }

    /// What a file of the given declared length is charged; `None` when the
    /// size it comes to in memory is not known beforehand.
    fn encrypted_file_charge(&self, declared: Option<u64>) -> u64 {
        declared
            .unwrap_or(self.max_encrypted_file_bytes)
            .min(self.max_encrypted_file_bytes)
            .saturating_mul(ENCRYPTED_FILE_MEMORY_MULTIPLE)
    }

    /// The body length a reservation is raised to cover once `needed` bytes
    /// of a body of undeclared length have arrived: the next whole step,
    /// never past the file ceiling.
    fn covered_after(&self, needed: u64) -> u64 {
        needed
            .max(1)
            .div_ceil(ENCRYPTED_FILE_GROWTH_STEP_BYTES)
            .saturating_mul(ENCRYPTED_FILE_GROWTH_STEP_BYTES)
            .min(self.max_encrypted_file_bytes)
    }

    /// The permits a file queues for after a step of its charge was not
    /// free: the charge of a file at the ceiling, so that it grows no
    /// further once it holds them, or the whole budget when that is less.
    fn ceiling_units(&self) -> u32 {
        MemoryBudget::units(self.encrypted_file_charge(None)).min(self.memory_budget.total)
    }

    /// How long one JWE-encrypted file may wait for the memory budget, all
    /// its waits together (`HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_WAIT_TIMEOUT`).
    /// Past it the file fails, so the worker that opened it is not held for
    /// as long as other files keep the budget.
    pub fn with_encrypted_memory_wait_timeout(mut self, timeout: Duration) -> Self {
        self.encrypted_memory_wait_timeout = timeout;
        self
    }

    /// Brings `reservation` up to `bytes` without waiting. `Ok(None)` when it
    /// now covers them; `Ok(Some(units))` when they are not free, with
    /// whatever was held released so that no file waits while holding a
    /// share; an error when `bytes` is more than the whole budget.
    fn hold(
        &self,
        reservation: &mut Option<MemoryReservation>,
        bytes: u64,
        shown: &str,
    ) -> StorageResult<Option<u32>> {
        let units = MemoryBudget::units(bytes);
        if units > self.memory_budget.total {
            return Err(self.failure(
                shown,
                format!(
                    "encrypted file {shown} needs about {bytes} bytes of memory, above the \
                     whole encrypted-file memory budget \
                     (HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_BUDGET_BYTES)"
                ),
            ));
        }
        if let Some(held) = reservation.as_mut() {
            if held.try_grow(units) {
                return Ok(None);
            }
            *reservation = None;
            return Ok(Some(units));
        }
        match self.memory_budget.try_reserve(units) {
            Some(held) => {
                *reservation = Some(held);
                Ok(None)
            }
            None => Ok(Some(units)),
        }
    }

    /// The wall-clock budget for downloading one JWE-encrypted file
    /// (`HFS_BULK_SUBMIT_ENCRYPTED_FILE_FETCH_TIMEOUT`). The idle read timeout
    /// resets on every chunk, so without it a body that drips a byte at a
    /// time holds a worker for as long as the provider likes.
    pub fn with_encrypted_file_fetch_timeout(mut self, timeout: Duration) -> Self {
        self.encrypted_file_fetch_timeout = timeout;
        self
    }

    /// The slowest a streamed (unencrypted) file may arrive:
    /// `bytes_per_sec` wire bytes per second
    /// (`HFS_BULK_SUBMIT_MIN_STREAM_BYTES_PER_SEC`) on average over each
    /// `window` spent waiting on the origin
    /// (`HFS_BULK_SUBMIT_MIN_STREAM_WINDOW`). A window below it fails the
    /// file, which is not requested again. A zero rate sets no floor.
    pub fn with_min_stream_rate(mut self, bytes_per_sec: u64, window: Duration) -> Self {
        self.min_stream_rate = MinStreamRate {
            bytes_per_sec,
            window,
        };
        self
    }

    /// Everything needed to (re-)issue the GET for one input file, owned so a
    /// resuming body stream can outlive the `open_file_stream` call.
    /// `streaming` picks the non-decoding clients.
    #[allow(clippy::too_many_arguments)]
    fn file_request(
        &self,
        streaming: bool,
        tenant: &TenantId,
        owner: Option<&str>,
        url: &str,
        request_headers: &[(String, String)],
        with_token: bool,
        oauth_metadata_urls: &[String],
    ) -> FileRequest {
        let (client, token_client) = if streaming {
            (&self.stream_client, &self.token_stream_client)
        } else {
            (&self.client, &self.token_client)
        };
        FileRequest {
            client: client.clone(),
            token_client: token_client.clone(),
            token_provider: self.token_provider.clone(),
            outbound_scope: self.outbound_scope.clone(),
            tenant: tenant.clone(),
            owner: owner.map(str::to_string),
            url: url.to_string(),
            shown_url: redact_url(url),
            request_headers: request_headers.to_vec(),
            with_token,
            oauth_metadata_urls: oauth_metadata_urls.to_vec(),
            detail_to_submitter: self.detail_to_submitter(),
            trusted_providers: self.trusted_providers.clone(),
        }
    }

    fn err(msg: impl Into<String>) -> StorageError {
        StorageError::Backend(BackendError::Internal {
            backend_name: "bulk-submit-fetch".to_string(),
            message: msg.into(),
            source: None,
        })
    }

    /// Builds a request with provider headers and (optionally) a bearer token.
    #[cfg(test)]
    async fn build_get(
        &self,
        tenant: &TenantId,
        owner: Option<&str>,
        url: &str,
        request_headers: &[(String, String)],
        with_token: bool,
        oauth_metadata_urls: &[String],
    ) -> StorageResult<reqwest::RequestBuilder> {
        self.file_request(
            false,
            tenant,
            owner,
            url,
            request_headers,
            with_token,
            oauth_metadata_urls,
        )
        .get(ACCEPT_GZIP, &[])
        .await
    }

    /// Reads a named sub-part of the `fileEncryptionKey` parameter.
    ///
    /// Accepts both the spec shape (`part[]` with `name`/`value[x]`) and the
    /// flattened shape some producers emit (`{"value": "…"}`).
    fn key_part<'a>(key: &'a Value, name: &str) -> Option<&'a Value> {
        key.get("part")
            .and_then(|p| p.as_array())
            .and_then(|arr| {
                arr.iter()
                    .find(|c| c.get("name").and_then(|n| n.as_str()) == Some(name))
            })
            .and_then(|c| {
                c.get("valueString")
                    .or_else(|| c.get("valueCoding"))
                    .or_else(|| c.get("valueCode"))
            })
            .or_else(|| key.get(name))
    }

    /// Turns the `fileEncryptionKey` descriptor into a usable key set, or
    /// `Ok(None)` when the submission is unencrypted.
    fn resolve_keys(
        &self,
        encryption_key: Option<&Value>,
    ) -> StorageResult<Option<DecryptionKeys>> {
        Self::resolve_keys_with(self.decryption_keys.clone(), encryption_key)
    }

    /// [Self::resolve_keys] for async callers. A `fileEncryptionKey.value`
    /// that is itself a JWE is unwrapped on the blocking pool; every other
    /// form is cheap and is resolved in place.
    async fn resolve_keys_off_runtime(
        &self,
        encryption_key: Option<&Value>,
    ) -> StorageResult<Option<DecryptionKeys>> {
        let wrapped = encryption_key
            .and_then(|key| Self::key_part(key, "value"))
            .and_then(|value| value.as_str())
            .is_some_and(|value| jwe::looks_like_jwe(value.as_bytes()));
        if !wrapped {
            return self.resolve_keys(encryption_key);
        }
        let private = self.decryption_keys.clone();
        let key = encryption_key.cloned();
        off_runtime(move || Self::resolve_keys_with(private, key.as_ref()))
            .await
            .map_err(Self::err)?
    }

    fn resolve_keys_with(
        private: Vec<PrivateKey>,
        encryption_key: Option<&Value>,
    ) -> StorageResult<Option<DecryptionKeys>> {
        let Some(key) = encryption_key else {
            return Ok(None);
        };

        // `coding` defaults to `jwe`; anything else is a scheme we do not know.
        let code = Self::key_part(key, "coding").and_then(|c| {
            c.get("code")
                .and_then(|v| v.as_str())
                .or_else(|| c.as_str())
                .map(str::to_string)
        });
        if let Some(code) = &code {
            if code != FILE_ENCRYPTION_TYPE_JWE {
                return Err(Self::err(format!(
                    "unsupported fileEncryptionKey.coding.code '{code}' (only \
                     '{FILE_ENCRYPTION_TYPE_JWE}' is defined)"
                )));
            }
        }

        let value = Self::key_part(key, "value")
            .and_then(|v| v.as_str())
            .ok_or_else(|| Self::err("fileEncryptionKey.value is required"))?;

        // The spec calls `value` "the JSON Web Encryption structure to deliver a
        // Content Encryption Key". When it *is* a JWE, unwrap it with a locally
        // configured private key; otherwise it carries the CEK directly.
        let cek = if jwe::looks_like_jwe(value.as_bytes()) {
            let payload = jwe::decrypt(value.as_bytes(), &DecryptionKeys::private(private.clone()))
                .map_err(|e| Self::err(format!("unwrapping fileEncryptionKey.value: {e}")))?;
            interpret_cek(&payload).ok_or_else(|| {
                Self::err("fileEncryptionKey.value unwrapped to unusable key material")
            })?
        } else {
            interpret_cek(value.as_bytes()).ok_or_else(|| {
                Self::err(
                    "fileEncryptionKey.value is neither a JWE, an `oct` JWK, nor \
                     base64url-encoded key material",
                )
            })?
        };

        Ok(Some(DecryptionKeys {
            shared: Some(cek),
            private,
        }))
    }

    /// Decrypts a downloaded file when the submission is encrypted.
    ///
    /// A `fileEncryptionKey` means the provider SHALL have encrypted the file,
    /// so a non-JWE payload is an error rather than a silent plaintext accept.
    ///
    /// The error is the bare reason: it describes the body a URL answered
    /// with, so the caller words it for the submitter with [`Self::failure`].
    ///
    /// The decode, the AEAD pass and the inflate run on the blocking pool.
    async fn decrypt_file(
        &self,
        bytes: Vec<u8>,
        keys: Option<&DecryptionKeys>,
    ) -> Result<Vec<u8>, String> {
        let Some(keys) = keys else {
            return Ok(bytes);
        };
        let keys = keys.clone();
        let max_bytes = self.max_encrypted_file_bytes;
        off_runtime(move || {
            if !jwe::looks_like_jwe(&bytes) {
                return Err("fileEncryptionKey was supplied but the file is not a JWE".to_string());
            }
            jwe::decrypt_with_limit(&bytes, &keys, max_bytes)
        })
        .await
        .unwrap_or_else(Err)
    }

    /// Downloads a whole file, re-fetching it from the start when the
    /// transfer breaks (bounded by the retry policy). Used for JWE files,
    /// which are buffered anyway, so there is no offset to resume from.
    ///
    /// The body is read only once `reservation` covers the file's charge
    /// against the memory budget, or the first step of it when the length is
    /// not declared; the charge then follows the body as it arrives. When
    /// the charge, or a further step of it, is not free the attempt ends
    /// with [`WholeFile::NeedsBudget`], the response dropped and nothing
    /// held.
    async fn fetch_whole_file(
        &self,
        request: &FileRequest,
        reservation: &mut Option<MemoryReservation>,
    ) -> StorageResult<WholeFile> {
        let shown = &request.shown_url;
        let mut retries = 0u32;
        loop {
            let cause = match request.send(ACCEPT_GZIP, &[]).await {
                Err(Retry::Fatal(message)) => return Err(Self::err(message)),
                // The first GET failing to connect is final, as for a streamed
                // file; only a transfer that already started is retried.
                Err(Retry::Transient(message)) if retries == 0 => {
                    return Err(self.failure(shown, message));
                }
                Err(Retry::Transient(message)) => message,
                // A server error on a re-fetch is as transient as the break was.
                Ok(resp) if resp.status().is_server_error() && retries > 0 => {
                    format!("file GET {shown} returned HTTP {} on retry", resp.status())
                }
                Ok(resp) if !resp.status().is_success() => {
                    return Err(self.failure(
                        shown,
                        format!("file GET {shown} returned HTTP {}", resp.status()),
                    ));
                }
                Ok(resp) => {
                    let limit = self.max_encrypted_file_bytes;
                    let declared = resp.content_length();
                    // Refused without a byte read, so it needs no share;
                    // re-fetching a file that is too large cannot help.
                    if let Some(declared) = declared
                        && declared > limit
                    {
                        return Err(self.failure(
                            shown,
                            declared_above_ceiling(
                                "file",
                                shown,
                                declared,
                                limit,
                                ENCRYPTED_FILE_CEILING_SETTING,
                            ),
                        ));
                    }
                    let covered = declared.unwrap_or_else(|| self.covered_after(0));
                    if let Some(units) = self.hold(
                        reservation,
                        self.encrypted_file_charge(Some(covered)),
                        shown,
                    )? {
                        return Ok(WholeFile::NeedsBudget(units));
                    }
                    match self.read_charged(resp, covered, reservation, shown).await? {
                        ChargedBody::Whole(bytes) => return Ok(WholeFile::Ready(bytes)),
                        ChargedBody::NeedsBudget(units) => {
                            return Ok(WholeFile::NeedsBudget(units));
                        }
                        ChargedBody::Broken(cause) => cause,
                    }
                }
            };
            if retries >= self.retry.max_retries {
                tracing::warn!(
                    url = %shown,
                    retries,
                    error = %cause,
                    "bulk-submit encrypted file could not be downloaded whole"
                );
                return Err(
                    self.failure(shown, format!("{cause} (gave up after {retries} retries)"))
                );
            }
            retries += 1;
            tracing::warn!(
                url = %shown,
                attempt = retries,
                max_attempts = self.retry.max_retries,
                error = %cause,
                "bulk-submit encrypted file transfer failed; re-fetching the whole file"
            );
            tokio::time::sleep(self.retry.delay(retries)).await;
        }
    }

    /// Collects the body of an encrypted file, of which `reservation`
    /// already covers the first `covered` bytes. Before a chunk that takes
    /// the body past what is covered is kept, the reservation is raised to
    /// the next step (#3541), so a body of undeclared length holds the
    /// charge of what has arrived rather than of a file at the ceiling. A
    /// step that is not free ends the read with
    /// [`ChargedBody::NeedsBudget`] for [`Self::ceiling_units`]: the file
    /// never waits while it holds a share. A body that passes the file
    /// ceiling fails as soon as it does.
    async fn read_charged(
        &self,
        resp: reqwest::Response,
        mut covered: u64,
        reservation: &mut Option<MemoryReservation>,
        shown: &str,
    ) -> StorageResult<ChargedBody> {
        let limit = self.max_encrypted_file_bytes;
        let mut body = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(e) => {
                    return Ok(ChargedBody::Broken(format!(
                        "reading file {shown}: {}",
                        error_chain(&e)
                    )));
                }
            };
            let needed = body.len() as u64 + chunk.len() as u64;
            if needed > limit {
                return Err(self.failure(
                    shown,
                    body_above_ceiling("file", shown, limit, ENCRYPTED_FILE_CEILING_SETTING),
                ));
            }
            if needed > covered {
                let target = self.covered_after(needed);
                if self
                    .hold(reservation, self.encrypted_file_charge(Some(target)), shown)?
                    .is_some()
                {
                    return Ok(ChargedBody::NeedsBudget(self.ceiling_units()));
                }
                covered = target;
            }
            body.extend_from_slice(&chunk);
        }
        Ok(ChargedBody::Whole(body))
    }

    /// Downloads and decrypts one JWE file under the memory budget, and
    /// returns the plaintext holding a share of the budget for its own size.
    ///
    /// The download budget (`HFS_BULK_SUBMIT_ENCRYPTED_FILE_FETCH_TIMEOUT`)
    /// covers each attempt to read the body, not the wait for memory: a file
    /// whose charge is not free drops its response, waits its turn holding
    /// nothing, and is requested again once it holds the charge. The waits
    /// of one file together are bounded by
    /// `HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_WAIT_TIMEOUT`, past which the file
    /// fails (#3541). Every wait is added to `waited`, whatever the outcome,
    /// so the caller can tell it from the time spent fetching (#3796).
    async fn fetch_decrypted(
        &self,
        request: &FileRequest,
        keys: &DecryptionKeys,
        waited: &mut Duration,
    ) -> StorageResult<ReservedBytes> {
        let shown = &request.shown_url;
        let mut reservation = None;
        let mut wait_left = self.encrypted_memory_wait_timeout;
        loop {
            // Final, like a file past its byte ceiling: fetching it again
            // would only hold the worker for another budget.
            let fetched = tokio::time::timeout(
                self.encrypted_file_fetch_timeout,
                self.fetch_whole_file(request, &mut reservation),
            )
            .await
            .map_err(|_| {
                Self::err(format!(
                    "encrypted file {shown} was not downloaded within {} s \
                     (HFS_BULK_SUBMIT_ENCRYPTED_FILE_FETCH_TIMEOUT)",
                    self.encrypted_file_fetch_timeout.as_secs()
                ))
            })??;
            let units = match fetched {
                WholeFile::NeedsBudget(units) => units,
                WholeFile::Ready(bytes) => {
                    // A `zip` payload inflates up to the file ceiling
                    // whatever the length of the JWE around it.
                    let short = if jwe::may_inflate(&bytes) {
                        self.hold(&mut reservation, self.encrypted_file_charge(None), shown)?
                    } else {
                        if let Some(held) = reservation.as_mut() {
                            held.shrink_to(MemoryBudget::units(
                                self.encrypted_file_charge(Some(bytes.len() as u64)),
                            ));
                        }
                        None
                    };
                    match short {
                        Some(units) => units,
                        None => {
                            let bytes =
                                self.decrypt_file(bytes, Some(keys)).await.map_err(|e| {
                                    self.failure(shown, format!("decrypting file {shown}: {e}"))
                                })?;
                            if let Some(held) = reservation.as_mut() {
                                held.shrink_to(MemoryBudget::units(bytes.capacity() as u64));
                            }
                            return Ok(ReservedBytes {
                                bytes,
                                _reservation: reservation,
                            });
                        }
                    }
                }
            };
            tracing::info!(
                url = %shown,
                bytes = u64::from(units) * MEMORY_BUDGET_UNIT_BYTES,
                "bulk-submit encrypted file is waiting for the encrypted-file memory budget \
                 (HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_BUDGET_BYTES)"
            );
            let waiting_since = tokio::time::Instant::now();
            let held = tokio::time::timeout(wait_left, self.memory_budget.reserve(units)).await;
            let this_wait = waiting_since.elapsed();
            *waited = waited.saturating_add(this_wait);
            let held = held.map_err(|_| {
                let waited = self.encrypted_memory_wait_timeout;
                tracing::warn!(
                    url = %shown,
                    ?waited,
                    "bulk-submit encrypted file gave up waiting for the encrypted-file \
                     memory budget (HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_WAIT_TIMEOUT)"
                );
                Self::err(format!(
                    "encrypted file {shown} waited {waited:?} for memory that other \
                         encrypted files hold (HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_WAIT_TIMEOUT); \
                         the files in flight share HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_BUDGET_BYTES"
                ))
            })?;
            wait_left = wait_left.saturating_sub(this_wait);
            reservation = Some(held);
        }
    }

    /// Opens one input file for [`SubmitInputFetcher::open_file_stream`],
    /// adding to `waited` the time spent waiting for the encrypted-file
    /// memory budget.
    #[allow(clippy::too_many_arguments)]
    async fn open_file(
        &self,
        tenant: &TenantId,
        owner: Option<&str>,
        url: &str,
        request_headers: &[(String, String)],
        requires_access_token: bool,
        oauth_metadata_urls: &[String],
        encryption_key: Option<&Value>,
        waited: &mut Duration,
    ) -> StorageResult<OpenedFile> {
        self.check_source(url)?;
        // Resolve the key before the fetch so a misconfigured submission fails
        // without pulling the file body.
        let keys = self.resolve_keys_off_runtime(encryption_key).await?;
        if let Some(keys) = &keys {
            // A JWE is a single AEAD ciphertext whose authentication tag is the
            // final segment: no plaintext may be released before the whole body
            // has been read and the tag verified. Encrypted files are therefore
            // necessarily buffered; unencrypted ones stream.
            let request = self.file_request(
                false,
                tenant,
                owner,
                url,
                request_headers,
                requires_access_token,
                oauth_metadata_urls,
            );
            let plaintext = self.fetch_decrypted(&request, keys, waited).await?;
            let len = plaintext.bytes.len() as u64;
            return Ok((
                Box::new(tokio::io::BufReader::new(std::io::Cursor::new(plaintext))),
                Some(len),
            ));
        }

        let request = self.file_request(
            true,
            tenant,
            owner,
            url,
            request_headers,
            requires_access_token,
            oauth_metadata_urls,
        );
        let shown = request.shown_url.clone();
        let resp = request.send(ACCEPT_GZIP, &[]).await.map_err(|e| match e {
            Retry::Transient(message) => self.failure(&shown, message),
            Retry::Fatal(message) => Self::err(message),
        })?;
        if !resp.status().is_success() {
            return Err(self.failure(
                &shown,
                format!("file GET {shown} returned HTTP {}", resp.status()),
            ));
        }
        let encoding = body_encoding(resp.headers())
            .map_err(|e| self.failure(&shown, format!("file GET {shown}: {e}")))?;
        // The advertised size, when trustworthy: for a gzip body Content-Length
        // is the compressed size and a byte-based percentage would overshoot.
        let content_length = match encoding {
            BodyEncoding::Identity => resp.content_length(),
            BodyEncoding::Gzip => None,
        };
        // Stream the body straight through to the ingestion engine, so peak
        // memory stays bounded by the buffer size rather than by the file size.
        let wire = Box::pin(
            ResumableBody::new(request, resp, encoding, self.retry, self.min_stream_rate)
                .into_stream(),
        );
        let reader = StreamReader::new(wire);
        let reader: Box<dyn AsyncBufRead + Send + Unpin> = match encoding {
            BodyEncoding::Identity => Box::new(tokio::io::BufReader::new(reader)),
            BodyEncoding::Gzip => {
                let mut decoder = async_compression::tokio::bufread::GzipDecoder::new(reader);
                // Concatenated gzip members are one valid file, as reqwest reads them.
                decoder.multiple_members(true);
                Box::new(tokio::io::BufReader::new(decoder))
            }
        };
        Ok((reader, content_length))
    }
}

/// The encrypted-file memory budget used when none is set: room for one file
/// at the ceiling, [`ENCRYPTED_FILE_MEMORY_MULTIPLE`] times it.
pub fn default_encrypted_memory_budget(max_encrypted_file_bytes: u64) -> u64 {
    max_encrypted_file_bytes.saturating_mul(ENCRYPTED_FILE_MEMORY_MULTIPLE)
}

/// The text of a failed request for the manifest's `error` artifact: the
/// detail itself when the operator listed the Data Provider origins, otherwise
/// a fixed sentence, with the detail logged at `warn`.
fn submitter_text(detail_to_submitter: bool, shown: &str, detail: String) -> String {
    if detail_to_submitter {
        return detail;
    }
    tracing::warn!(
        url = %shown,
        error = %detail,
        "bulk-submit request failed; without HFS_BULK_SUBMIT_TRUSTED_PROVIDERS the detail stays in the log"
    );
    withheld_text(shown)
}

/// The fixed sentence the submitter reads in place of a withheld detail.
fn withheld_text(shown: &str) -> String {
    format!("fetching {shown} failed; the reason is in the server log")
}

/// Refuses, with a proxy set, a URL whose host name resolves to any private
/// address. The text reads like any other failed fetch, and which name was
/// refused goes to the log at `warn` (#3649).
///
/// It is the last check before a request is sent: a request that its key or
/// its token refuses fails with that refusal whatever the name resolves to
/// (#3807).
async fn refuse_inward_name(
    trusted_providers: &TrustedProviders,
    detail_to_submitter: bool,
    url: &str,
    shown: &str,
) -> Result<(), String> {
    match trusted_providers.resolved_refusal(url).await {
        None => Ok(()),
        Some(reason) => Err(submitter_text(
            detail_to_submitter,
            shown,
            format!("{shown} {reason} (its host name resolves to such an address)"),
        )),
    }
}

/// Why a capped read did not return the whole body.
enum ReadCapped {
    /// The body passed its ceiling; re-fetching cannot help.
    TooLarge(String),
    /// The transfer broke; the cause, as [`error_chain`] renders it.
    Broken(String),
}

/// Collects a response body of at most `limit` decoded bytes, failing as soon
/// as the ceiling is passed rather than after the whole body has been
/// buffered. A `Content-Length` above the ceiling fails before any byte is
/// read; a gzip body has none, so its decoded chunks are counted. `what` names
/// the body and `setting` the variable that raises its ceiling.
async fn read_capped(
    resp: reqwest::Response,
    limit: u64,
    what: &str,
    shown: &str,
    setting: &str,
) -> Result<Vec<u8>, ReadCapped> {
    if let Some(declared) = resp.content_length()
        && declared > limit
    {
        return Err(ReadCapped::TooLarge(declared_above_ceiling(
            what, shown, declared, limit, setting,
        )));
    }
    let mut body = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| {
            ReadCapped::Broken(format!("reading {what} {shown}: {}", error_chain(&e)))
        })?;
        if body.len() as u64 + chunk.len() as u64 > limit {
            return Err(ReadCapped::TooLarge(body_above_ceiling(
                what, shown, limit, setting,
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The refusal of a body whose declared length is above its ceiling.
fn declared_above_ceiling(
    what: &str,
    shown: &str,
    declared: u64,
    limit: u64,
    setting: &str,
) -> String {
    format!("{what} {shown} declares {declared} bytes, above the {limit}-byte ceiling ({setting})")
}

/// The refusal of a body that passed its ceiling while it was read.
fn body_above_ceiling(what: &str, shown: &str, limit: u64, setting: &str) -> String {
    format!("{what} {shown} exceeds the {limit}-byte ceiling on its decoded body ({setting})")
}

/// Runs CPU-bound JWE work on the blocking pool, so that no runtime thread is
/// held for its duration and a caller that is dropped does not wait for it.
/// The work itself runs to completion once started.
async fn off_runtime<T, F>(work: F) -> Result<T, String>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| format!("JWE decryption task did not finish: {e}"))
}

/// Interprets raw key material as an AES key.
///
/// Accepts an `oct` JWK, a base64url-encoded key, or (for a CEK recovered from
/// a JWE payload) raw bytes of a valid AES/AES-CBC-HMAC key length.
fn interpret_cek(bytes: &[u8]) -> Option<Vec<u8>> {
    const KEY_LENGTHS: [usize; 5] = [16, 24, 32, 48, 64];

    if let Ok(text) = std::str::from_utf8(bytes) {
        let text = text.trim();
        if text.starts_with('{') {
            // An `oct` JWK: {"kty":"oct","k":"<base64url>"}.
            if let Ok(jwk) = serde_json::from_str::<Value>(text) {
                if let Some(k) = jwk.get("k").and_then(|v| v.as_str()) {
                    return base64::Engine::decode(
                        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                        k.trim_end_matches('='),
                    )
                    .ok();
                }
            }
            return None;
        }
        if let Ok(decoded) = base64::Engine::decode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            text.trim_end_matches('='),
        ) {
            if KEY_LENGTHS.contains(&decoded.len()) {
                return Some(decoded);
            }
        }
    }
    // Raw bytes — only plausible for a CEK recovered from a JWE payload.
    KEY_LENGTHS.contains(&bytes.len()).then(|| bytes.to_vec())
}

/// `Accept-Encoding` of a first request: the provider may compress.
const ACCEPT_GZIP: &str = "gzip";
/// `Accept-Encoding` of a ranged resume: offsets are only meaningful on the
/// identity representation.
const ACCEPT_IDENTITY: &str = "identity";

/// An owned description of one input-file GET, re-issuable for resumes.
#[derive(Clone)]
struct FileRequest {
    client: reqwest::Client,
    /// `client` following no redirect: the one a request with a token is
    /// sent on (see [`Self::send_as`]).
    token_client: reqwest::Client,
    token_provider: Option<Arc<dyn FileTokenProvider>>,
    outbound_scope: String,
    /// The tenant the submission belongs to, the one a token is obtained for.
    tenant: TenantId,
    /// The client that owns the submission (see [`FileTokenProvider::token`]).
    owner: Option<String>,
    url: String,
    /// `url` with its query string, fragment and credentials redacted: the
    /// only form that may appear in an error message or a log line.
    shown_url: String,
    request_headers: Vec<(String, String)>,
    with_token: bool,
    oauth_metadata_urls: Vec<String>,
    /// See [`HttpSubmitInputFetcher::detail_to_submitter`].
    detail_to_submitter: bool,
    /// The origin and address rules the name is checked against before each
    /// send.
    trusted_providers: TrustedProviders,
}

impl FileRequest {
    /// Builds the GET with provider headers and (optionally) a fresh bearer
    /// token — a resume hours into a transfer must not reuse an expired one.
    /// Sent as built, it follows redirects on the client's policy; with a
    /// token, [`Self::send_as`] follows them itself instead.
    #[cfg(test)]
    async fn get(
        &self,
        accept_encoding: &str,
        extra_headers: &[(header::HeaderName, String)],
    ) -> StorageResult<reqwest::RequestBuilder> {
        self.get_at(
            &self.client,
            &self.url,
            self.with_token,
            accept_encoding,
            extra_headers,
        )
        .await
    }

    /// [`Self::get`] for `url` (the request's URL or a hop of a redirect) on
    /// `client`, with a token obtained for `url` when `with_token`.
    async fn get_at(
        &self,
        client: &reqwest::Client,
        url: &str,
        with_token: bool,
        accept_encoding: &str,
        extra_headers: &[(header::HeaderName, String)],
    ) -> StorageResult<reqwest::RequestBuilder> {
        let shown = redact_url(url);
        let mut rb = client
            .get(url)
            .header(header::ACCEPT_ENCODING, accept_encoding);
        for (name, value) in extra_headers {
            rb = rb.header(name.clone(), value.as_str());
        }
        if with_token {
            let Some(provider) = &self.token_provider else {
                return Err(HttpSubmitInputFetcher::err(format!(
                    "{shown} requires an access token but no outbound auth is configured"
                )));
            };
            let token = provider
                .token(
                    &self.tenant,
                    self.owner.as_deref(),
                    &self.oauth_metadata_urls,
                    &self.outbound_scope,
                    url,
                )
                .await
                .map_err(|e| {
                    let detail = format!("{shown} requires an access token: {e}");
                    // A refusal by the origin policy names what to list; a
                    // discovery or token failure can carry the status of a
                    // request to the submitter's metadata URL.
                    let text = match e {
                        FileTokenError::Unavailable(_) => {
                            submitter_text(self.detail_to_submitter, &shown, detail)
                        }
                        FileTokenError::UntrustedProvider { .. }
                        | FileTokenError::UntrustedDestination { .. }
                        | FileTokenError::UnboundProvider { .. }
                        | FileTokenError::UnboundClient { .. } => detail,
                    };
                    HttpSubmitInputFetcher::err(text)
                })?;
            rb = rb.bearer_auth(token);
        }
        // Provider-supplied headers take precedence (applied last), except
        // the ones that would route the request or reframe it: the kick-off
        // refuses those, and a submission stored before it did is skipped.
        for (name, value) in &self.request_headers {
            if is_refused_file_request_header(name) {
                tracing::warn!(header = %name, "skipping a routing or framing fileRequestHeader");
                continue;
            }
            rb = rb.header(name.as_str(), value.as_str());
        }
        Ok(rb)
    }

    /// Sends the GET (see [`Self::send_as`]).
    async fn send(
        &self,
        accept_encoding: &str,
        extra_headers: &[(header::HeaderName, String)],
    ) -> Result<reqwest::Response, Retry> {
        self.send_as("file GET", accept_encoding, extra_headers)
            .await
    }

    /// Sends the GET; `what` names it in a failure. A transport failure is
    /// [`Retry::Transient`]; a request that cannot even be built (no token)
    /// is [`Retry::Fatal`], and so is a host that resolved only to refused
    /// addresses or, with a proxy set, to any (see [`refuse_inward_name`],
    /// which runs once the request is built). That last failure reads, to
    /// the submitter, like any other transport failure: which name resolved
    /// inward stays in the server log.
    ///
    /// Without a token the client follows redirects on its own policy. With
    /// one, a redirect is followed here, at most [`MAX_REDIRECTS`] times
    /// (#3733): each hop is checked like a hop the policy follows, a hop on
    /// the same origin is sent with a token obtained again for the hop's URL,
    /// so the token source's rules (the tenant's provider locations, the
    /// token's destinations) apply to every URL that receives it, and a hop
    /// to another origin is sent without a token, as the client would send
    /// it, on the client that follows the rest of the chain on its own.
    async fn send_as(
        &self,
        what: &str,
        accept_encoding: &str,
        extra_headers: &[(header::HeaderName, String)],
    ) -> Result<reqwest::Response, Retry> {
        let fatal = |e: StorageError| Retry::Fatal(e.to_string());
        let mut url = self.url.clone();
        let mut shown = self.shown_url.clone();
        let mut with_token = self.with_token;
        let mut hops = 0;
        loop {
            let client = if with_token {
                &self.token_client
            } else {
                &self.client
            };
            let rb = self
                .get_at(client, &url, with_token, accept_encoding, extra_headers)
                .await
                .map_err(fatal)?;
            refuse_inward_name(
                &self.trusted_providers,
                self.detail_to_submitter,
                &url,
                &shown,
            )
            .await
            .map_err(Retry::Fatal)?;
            let resp = rb.send().await.map_err(|e| {
                let message = format!("{what} {} failed: {}", self.shown_url, error_chain(&e));
                if crate::bulk_submit_egress::is_blocked_resolution(&e) {
                    Retry::Fatal(submitter_text(
                        self.detail_to_submitter,
                        &self.shown_url,
                        message,
                    ))
                } else {
                    Retry::Transient(message)
                }
            })?;
            if !with_token {
                return Ok(resp);
            }
            let Some(next) = redirect_target(&resp) else {
                return Ok(resp);
            };
            if hops >= MAX_REDIRECTS {
                return Err(Retry::Fatal(format!(
                    "{what} {} was redirected more than {MAX_REDIRECTS} times",
                    self.shown_url
                )));
            }
            hops += 1;
            if let Some(reason) = self.trusted_providers.hop_refusal(next.as_str()) {
                return Err(Retry::Fatal(format!(
                    "{what} {} was {reason}",
                    self.shown_url
                )));
            }
            let same_origin =
                reqwest::Url::parse(&url).is_ok_and(|current| current.origin() == next.origin());
            with_token = same_origin;
            url = next.to_string();
            shown = redact_url(&url);
        }
    }
}

/// Why one attempt at a file failed.
#[derive(Debug)]
enum Retry {
    /// Worth another attempt: the transfer broke, the connection failed.
    Transient(String),
    /// Another attempt cannot help: an HTTP error, a changed file.
    Fatal(String),
}

/// How a file body is encoded on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyEncoding {
    Identity,
    Gzip,
}

/// Reads `Content-Encoding`. Only what the fetcher asks for (`gzip`) is
/// accepted; anything else would reach the NDJSON parser as garbage.
fn body_encoding(headers: &HeaderMap) -> Result<BodyEncoding, String> {
    let Some(value) = headers.get(header::CONTENT_ENCODING) else {
        return Ok(BodyEncoding::Identity);
    };
    let value = value
        .to_str()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match value.as_str() {
        "" | "identity" => Ok(BodyEncoding::Identity),
        "gzip" | "x-gzip" => Ok(BodyEncoding::Gzip),
        other => Err(format!("unsupported Content-Encoding '{other}'")),
    }
}

/// The validator an `If-Range` may carry: a strong `ETag` (weak ones are not
/// allowed there), else `Last-Modified` — with the header it came from, so a
/// later response can be compared on the same one.
fn if_range_validator(headers: &HeaderMap) -> Option<(header::HeaderName, String)> {
    let etag = header_text(headers, &header::ETAG).filter(|etag| !etag.starts_with("W/"));
    match etag {
        Some(etag) => Some((header::ETAG, etag.to_string())),
        None => header_text(headers, &header::LAST_MODIFIED)
            .map(|modified| (header::LAST_MODIFIED, modified.to_string())),
    }
}

/// A header's trimmed, non-empty text value.
fn header_text<'a>(headers: &'a HeaderMap, name: &header::HeaderName) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

/// Splits `Content-Range: bytes <range>/<complete length or *>`.
fn content_range_parts(headers: &HeaderMap) -> Option<(&str, Option<u64>)> {
    let value = headers.get(header::CONTENT_RANGE)?.to_str().ok()?;
    let (range, complete) = value.trim().strip_prefix("bytes ")?.split_once('/')?;
    Some((range.trim(), complete.trim().parse().ok()))
}

/// Parses `Content-Range: bytes <first>-<last>/<complete length or *>` into
/// `(first, last, complete length)`; an inverted or out-of-length range is
/// not usable.
fn parse_content_range(headers: &HeaderMap) -> Option<(u64, u64, Option<u64>)> {
    let (range, complete) = content_range_parts(headers)?;
    let (first, last) = range.split_once('-')?;
    let first: u64 = first.trim().parse().ok()?;
    let last: u64 = last.trim().parse().ok()?;
    if last < first || complete.is_some_and(|complete| last >= complete) {
        return None;
    }
    Some((first, last, complete))
}

/// Parses the `Content-Range: bytes */<complete length>` of a `416`.
fn parse_unsatisfied_range(headers: &HeaderMap) -> Option<u64> {
    let (range, complete) = content_range_parts(headers)?;
    if range != "*" {
        return None;
    }
    complete
}

type BodyStream = Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>;

/// A file body that re-requests what is left when the transfer breaks.
///
/// It sits below any content decoding, so `delivered` counts wire bytes —
/// exactly the offset a `Range` request names.
struct ResumableBody {
    request: FileRequest,
    body: Option<BodyStream>,
    encoding: BodyEncoding,
    /// Wire bytes handed on so far.
    delivered: u64,
    /// Bytes still to drop from the current body: a server that ignored
    /// `Range` resent the file from its start.
    skip: u64,
    /// `If-Range` validator taken from the first response, with its header.
    validator: Option<(header::HeaderName, String)>,
    /// Complete length of the file, once a response said.
    complete_length: Option<u64>,
    /// Offset at which the current body ends, when its response said: the
    /// last byte of a `206` range plus one, or the length of a whole file.
    body_end: Option<u64>,
    /// Consecutive failed attempts since the body last got further.
    retries: u32,
    /// `delivered` when `retries` was last reset: only bytes past it are
    /// progress, so a resent prefix that breaks again does not count.
    progress_mark: u64,
    policy: RetryPolicy,
    /// Wire bytes received against time spent waiting on the origin.
    meter: RateMeter,
}

impl ResumableBody {
    fn new(
        request: FileRequest,
        first: reqwest::Response,
        encoding: BodyEncoding,
        policy: RetryPolicy,
        floor: MinStreamRate,
    ) -> Self {
        let (validator, complete_length) = match encoding {
            BodyEncoding::Identity => (if_range_validator(first.headers()), first.content_length()),
            BodyEncoding::Gzip => (None, None),
        };
        Self {
            request,
            body: Some(Box::pin(first.bytes_stream())),
            encoding,
            delivered: 0,
            skip: 0,
            validator,
            complete_length,
            body_end: complete_length,
            retries: 0,
            progress_mark: 0,
            policy,
            meter: RateMeter::new(floor),
        }
    }

    /// The body as a stream of wire chunks; it ends after the first error.
    fn into_stream(self) -> impl Stream<Item = std::io::Result<Bytes>> + Send + 'static {
        futures::stream::unfold(Some(self), |state| async move {
            let mut body = state?;
            match body.next_chunk().await {
                Ok(Some(chunk)) => Some((Ok(chunk), Some(body))),
                Ok(None) => None,
                Err(e) => Some((Err(e), None)),
            }
        })
        // StreamReader re-polls after EOF and `unfold` panics when polled after None.
        .fuse()
    }

    async fn next_chunk(&mut self) -> std::io::Result<Option<Bytes>> {
        let mut asked = tokio::time::Instant::now();
        loop {
            let Some(body) = self.body.as_mut() else {
                return Ok(None);
            };
            let cause = match body.next().await {
                // hyper reports a body cut short of its Content-Length or its
                // final chunk as an error, but a well-framed body can still
                // stop short of the file: a short 206, a shrunken resend.
                None => match self.missing_tail() {
                    None => {
                        self.body = None;
                        return Ok(None);
                    }
                    Some(cause) => cause,
                },
                Some(Ok(mut chunk)) => {
                    let arrived = tokio::time::Instant::now();
                    let waited = arrived.duration_since(asked);
                    asked = arrived;
                    if let Err(window) = self.meter.record(waited, chunk.len() as u64) {
                        self.body = None;
                        return Err(self.too_slow(window));
                    }
                    if self.skip > 0 {
                        let dropped = self.skip.min(chunk.len() as u64);
                        chunk = chunk.slice(dropped as usize..);
                        self.skip -= dropped;
                    }
                    if chunk.is_empty() {
                        continue;
                    }
                    self.delivered += chunk.len() as u64;
                    return Ok(Some(chunk));
                }
                Some(Err(e)) => format!(
                    "reading file {}: {}",
                    self.request.shown_url,
                    error_chain(&e)
                ),
            };
            self.body = None;
            let body = self.resume(cause).await?;
            self.body = Some(body);
        }
    }

    /// Why a body that ended cleanly is still not the whole file, or `None`
    /// when it is (as far as any response said).
    fn missing_tail(&self) -> Option<String> {
        let shown = &self.request.shown_url;
        if self.skip > 0 {
            return Some(format!(
                "file {shown} was resent shorter than the {} bytes already delivered",
                self.delivered
            ));
        }
        let end = self.complete_length.or(self.body_end)?;
        (self.delivered < end).then(|| {
            format!(
                "file {shown} body ended at byte {} of {end}",
                self.delivered
            )
        })
    }

    /// Re-requests the rest of the file, retrying transient failures within
    /// the policy. Returns the new body, or the error that ends the read.
    async fn resume(&mut self, mut cause: String) -> std::io::Result<BodyStream> {
        let shown = self.request.shown_url.clone();
        // The budget is for consecutive failures: a body that got further
        // since the last reset earns a fresh one. `delivered` only grows
        // toward a finite file, so this still ends.
        if self.delivered > self.progress_mark {
            self.progress_mark = self.delivered;
            self.retries = 0;
        }
        loop {
            if self.encoding == BodyEncoding::Gzip && self.delivered > 0 {
                return Err(self.give_up(format!(
                    "{cause} (the body is gzip-encoded, so it cannot be resumed with Range \
                     after {} bytes)",
                    self.delivered
                )));
            }
            if self.retries >= self.policy.max_retries {
                return Err(self.give_up(format!(
                    "{cause} (gave up after {} bytes and {} retries)",
                    self.delivered, self.retries
                )));
            }
            self.retries += 1;
            tracing::warn!(
                url = %shown,
                delivered_bytes = self.delivered,
                attempt = self.retries,
                max_attempts = self.policy.max_retries,
                error = %cause,
                "bulk-submit file stream failed mid-body; re-requesting the rest"
            );
            tokio::time::sleep(self.policy.delay(self.retries)).await;
            match self.reopen().await {
                Ok(body) => return Ok(body),
                Err(Retry::Transient(message)) => cause = message,
                Err(Retry::Fatal(message)) => return Err(self.give_up(message)),
            }
        }
    }

    fn give_up(&self, message: String) -> std::io::Error {
        tracing::warn!(
            url = %self.request.shown_url,
            delivered_bytes = self.delivered,
            retries = self.retries,
            error = %message,
            "bulk-submit file stream failed mid-body; the file cannot be completed"
        );
        // The cause is a status, a transport error or a property of the
        // body, like the errors of the first request: logged above, and
        // read by the submitter only when the operator listed the origins.
        std::io::Error::other(if self.request.detail_to_submitter {
            message
        } else {
            withheld_text(&self.request.shown_url)
        })
    }

    /// The error for a window below the rate floor. It ends the read: a
    /// resume would only give the origin another window. The message names
    /// the settings and states HFS's own limit, not what the origin answered,
    /// so the submitter reads it with or without trusted providers.
    fn too_slow(&self, window: BelowFloor) -> std::io::Error {
        let floor = self.meter.floor;
        let message = format!(
            "file {} sent {} bytes in {} s, below the floor of {} bytes/s averaged over {} s \
             (HFS_BULK_SUBMIT_MIN_STREAM_BYTES_PER_SEC, HFS_BULK_SUBMIT_MIN_STREAM_WINDOW)",
            self.request.shown_url,
            window.received,
            window.waited.as_secs_f64().ceil(),
            floor.bytes_per_sec,
            floor.window.as_secs_f64().ceil(),
        );
        tracing::warn!(
            url = %self.request.shown_url,
            delivered_bytes = self.delivered,
            window_bytes = window.received,
            window_secs = window.waited.as_secs_f64(),
            min_bytes_per_sec = floor.bytes_per_sec,
            "bulk-submit file stream is slower than the minimum rate; the file is abandoned"
        );
        std::io::Error::other(message)
    }

    /// Records a complete length a response stated, failing when it
    /// contradicts an earlier one.
    fn check_length(&mut self, length: u64) -> Result<(), Retry> {
        match self.complete_length {
            Some(expected) if expected != length => Err(Retry::Fatal(format!(
                "file {} changed size between requests ({expected} -> {length} bytes)",
                self.request.shown_url
            ))),
            _ => {
                self.complete_length = Some(length);
                Ok(())
            }
        }
    }

    /// One re-request. A gzip body is only ever re-fetched whole, before any
    /// byte of it was delivered; an identity body resumes at `delivered`.
    async fn reopen(&mut self) -> Result<BodyStream, Retry> {
        let shown = self.request.shown_url.clone();
        if self.encoding == BodyEncoding::Gzip {
            let resp = self.request.send(ACCEPT_GZIP, &[]).await?;
            let status = resp.status();
            if status.is_server_error() {
                return Err(Retry::Transient(format!(
                    "file GET {shown} returned HTTP {status} on retry"
                )));
            }
            if !status.is_success() {
                return Err(Retry::Fatal(format!(
                    "file GET {shown} returned HTTP {status} on retry"
                )));
            }
            if body_encoding(resp.headers()) != Ok(BodyEncoding::Gzip) {
                return Err(Retry::Fatal(format!(
                    "file GET {shown} changed its Content-Encoding on retry"
                )));
            }
            return Ok(Box::pin(resp.bytes_stream()));
        }

        let mut extra = vec![(header::RANGE, format!("bytes={}-", self.delivered))];
        if let Some((_, validator)) = &self.validator {
            extra.push((header::IF_RANGE, validator.clone()));
        }
        let resp = self.request.send(ACCEPT_IDENTITY, &extra).await?;
        let status = resp.status();
        // Only a body that will be spliced must be identity-encoded; an error
        // page may come compressed.
        if matches!(
            status,
            reqwest::StatusCode::PARTIAL_CONTENT | reqwest::StatusCode::OK
        ) && body_encoding(resp.headers()) != Ok(BodyEncoding::Identity)
        {
            return Err(Retry::Fatal(format!(
                "file GET {shown} answered a ranged resume with an encoded body"
            )));
        }
        match status {
            reqwest::StatusCode::PARTIAL_CONTENT => {
                let Some((first, last, complete)) = parse_content_range(resp.headers()) else {
                    return Err(Retry::Fatal(format!(
                        "file GET {shown} answered a ranged resume without a usable Content-Range"
                    )));
                };
                if first != self.delivered {
                    return Err(Retry::Fatal(format!(
                        "file GET {shown} resumed at byte {first}, not at byte {}",
                        self.delivered
                    )));
                }
                if let Some(complete) = complete {
                    self.check_length(complete)?;
                }
                self.skip = 0;
                self.body_end = Some(last + 1);
                Ok(Box::pin(resp.bytes_stream()))
            }
            reqwest::StatusCode::OK => {
                // With If-Range, a 200 carrying the same validator is a server
                // without Range support; any other means the file changed.
                if let Some((name, stored)) = &self.validator
                    && header_text(resp.headers(), name) != Some(stored.as_str())
                {
                    return Err(Retry::Fatal(format!(
                        "file {shown} changed between requests (If-Range did not match)"
                    )));
                }
                if let Some(length) = resp.content_length() {
                    self.check_length(length)?;
                }
                // The server ignored Range and resent the whole file.
                self.skip = self.delivered;
                self.body_end = resp.content_length();
                Ok(Box::pin(resp.bytes_stream()))
            }
            reqwest::StatusCode::RANGE_NOT_SATISFIABLE => {
                // Nothing lies past `delivered`: the break came after the last
                // byte, and the file was complete all along.
                match parse_unsatisfied_range(resp.headers()) {
                    Some(length) if length == self.delivered => {
                        self.check_length(length)?;
                        self.skip = 0;
                        self.body_end = Some(length);
                        Ok(Box::pin(futures::stream::empty()))
                    }
                    _ => Err(Retry::Fatal(format!(
                        "file GET {shown} returned HTTP {status} for a resume at byte {}",
                        self.delivered
                    ))),
                }
            }
            status if status.is_server_error() => Err(Retry::Transient(format!(
                "file GET {shown} returned HTTP {status} on retry"
            ))),
            status => Err(Retry::Fatal(format!(
                "file GET {shown} returned HTTP {status} on retry"
            ))),
        }
    }
}

#[async_trait]
impl SubmitInputFetcher for HttpSubmitInputFetcher {
    async fn fetch_manifest(
        &self,
        tenant: &TenantId,
        owner: Option<&str>,
        url: &str,
        request_headers: &[(String, String)],
        oauth_metadata_urls: &[String],
        encryption_key: Option<&Value>,
    ) -> StorageResult<RemoteManifest> {
        // The manifest itself may be protected; attempt with a token when one is
        // configured, falling back to anonymous when not.
        let with_token = self.token_provider.is_some() && !oauth_metadata_urls.is_empty();
        self.check_source(url)?;
        let shown = redact_url(url);
        let resp = self
            .file_request(
                false,
                tenant,
                owner,
                url,
                request_headers,
                with_token,
                oauth_metadata_urls,
            )
            .send_as("manifest GET", ACCEPT_GZIP, &[])
            .await
            .map_err(|e| match e {
                Retry::Transient(message) => self.failure(&shown, message),
                Retry::Fatal(message) => Self::err(message),
            })?;
        if !resp.status().is_success() {
            return Err(self.failure(
                &shown,
                format!("manifest GET {shown} returned HTTP {}", resp.status()),
            ));
        }
        let bytes = read_capped(
            resp,
            self.max_manifest_bytes,
            "manifest",
            &shown,
            "HFS_BULK_SUBMIT_MAX_MANIFEST_BYTES",
        )
        .await
        .map_err(|e| match e {
            // Passing the ceiling says how large a body the URL answered
            // with, so it is worded like any other failed fetch.
            ReadCapped::TooLarge(message) | ReadCapped::Broken(message) => {
                self.failure(&shown, message)
            }
        })?;

        // The spec has the provider encrypt the manifest as well as the files.
        // Manifests carry URLs rather than PHI and several providers leave them
        // in the clear, so a plaintext manifest is accepted with a warning while
        // a plaintext *file* is rejected outright.
        let keys = self.resolve_keys_off_runtime(encryption_key).await?;
        let bytes = match keys {
            Some(keys) if jwe::looks_like_jwe(&bytes) => {
                let max_bytes = self.max_manifest_bytes;
                off_runtime(move || jwe::decrypt_with_limit(&bytes, &keys, max_bytes))
                    .await
                    .unwrap_or_else(Err)
                    .map_err(|e| {
                        self.failure(&shown, format!("decrypting manifest {shown}: {e}"))
                    })?
            }
            Some(_) => {
                tracing::warn!(
                    manifest_url = %shown,
                    "fileEncryptionKey was supplied but the manifest is not encrypted"
                );
                bytes
            }
            None => bytes,
        };

        // Worded for the submitter like the status and transport errors: serde
        // quotes scalar content, so a body that is not a manifest would
        // otherwise be read back through the error artifact.
        serde_json::from_slice::<RemoteManifest>(&bytes)
            .map_err(|e| self.failure(&shown, format!("parsing manifest {shown}: {e}")))
    }

    /// Returns as soon as the response headers arrive; the body is read lazily
    /// as the caller consumes lines, and a transfer that breaks is resumed
    /// (see the module docs). JWE-encrypted files are the exception and are
    /// buffered whole (the authentication tag trails the ciphertext).
    async fn open_file_stream(
        &self,
        tenant: &TenantId,
        owner: Option<&str>,
        url: &str,
        request_headers: &[(String, String)],
        requires_access_token: bool,
        oauth_metadata_urls: &[String],
        encryption_key: Option<&Value>,
    ) -> StorageResult<OpenedFile> {
        let mut waited = Duration::ZERO;
        self.open_file(
            tenant,
            owner,
            url,
            request_headers,
            requires_access_token,
            oauth_metadata_urls,
            encryption_key,
            &mut waited,
        )
        .await
    }

    /// Reports the time a JWE-encrypted file waited for the encrypted-file
    /// memory budget, so that a wait behind other files is not counted as
    /// time spent fetching this one (#3796).
    async fn open_file_stream_timed(
        &self,
        tenant: &TenantId,
        owner: Option<&str>,
        url: &str,
        request_headers: &[(String, String)],
        requires_access_token: bool,
        oauth_metadata_urls: &[String],
        encryption_key: Option<&Value>,
    ) -> (StorageResult<OpenedFile>, Duration) {
        let mut waited = Duration::ZERO;
        let opened = self
            .open_file(
                tenant,
                owner,
                url,
                request_headers,
                requires_access_token,
                oauth_metadata_urls,
                encryption_key,
                &mut waited,
            )
            .await;
        (opened, waited)
    }

    async fn file_size(
        &self,
        tenant: &TenantId,
        owner: Option<&str>,
        url: &str,
        request_headers: &[(String, String)],
        requires_access_token: bool,
        oauth_metadata_urls: &[String],
    ) -> StorageResult<Option<u64>> {
        if !self.trusted_providers.permits_url(url)
            || self.trusted_providers.resolved_refusal(url).await.is_some()
        {
            // The GET that follows refuses the URL; the probe is best-effort
            // and says nothing.
            return Ok(None);
        }
        // Identity encoding on purpose: a gzip Content-Length would be the
        // compressed size, and the ingestion counts decompressed bytes. The
        // non-decoding client sends no `Accept-Encoding` of its own.
        // With a token the probe follows no redirect: a redirected HEAD is
        // not a success, so the size is unknown, and the token never reaches
        // a hop it was not obtained for (#3733).
        let client = if requires_access_token {
            &self.token_stream_client
        } else {
            &self.stream_client
        };
        let mut rb = client.head(url);
        if requires_access_token {
            let Some(provider) = &self.token_provider else {
                return Ok(None);
            };
            let token = match provider
                .token(
                    tenant,
                    owner,
                    oauth_metadata_urls,
                    &self.outbound_scope,
                    url,
                )
                .await
            {
                Ok(token) => token,
                Err(e) => {
                    tracing::warn!(url = %redact_url(url), %e, "skipping the size probe: no access token");
                    return Ok(None);
                }
            };
            rb = rb.bearer_auth(token);
        }
        for (name, value) in request_headers {
            if is_refused_file_request_header(name) {
                continue;
            }
            rb = rb.header(name.as_str(), value.as_str());
        }
        // Strictly best-effort: providers without HEAD support (405, 4xx/5xx,
        // network refusal) degrade to lazy per-file accumulation, never to an
        // error. The size comes from the Content-Length *header* — a HEAD
        // response has no payload, so `Response::content_length()` (the body
        // size hint) reports 0 regardless of what the header advertises.
        match rb.send().await {
            Ok(resp) if resp.status().is_success() => Ok(resp
                .headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())),
            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use aes_gcm::aead::consts::U12;
    use aes_gcm::aead::{Aead, KeyInit, Payload};
    use aes_gcm::{Aes256Gcm, Nonce};
    use base64::Engine;
    use serde_json::json;

    fn tenant() -> TenantId {
        TenantId::new("t")
    }

    const B64URL: base64::engine::general_purpose::GeneralPurpose =
        base64::engine::general_purpose::URL_SAFE_NO_PAD;

    #[test]
    fn routing_and_framing_headers_are_refused_whatever_their_case() {
        for name in [
            "Host",
            "host",
            "HOST",
            " Host ",
            "Range",
            "If-Range",
            "Accept-Encoding",
            "Connection",
            "Transfer-Encoding",
            "Content-Length",
            "TE",
            "Trailer",
            "Upgrade",
            "Keep-Alive",
            "Proxy-Authorization",
            "proxy-connection",
            "range",
            " If-Range ",
            "ACCEPT-ENCODING",
            "Forwarded",
            "forwarded",
            "X-Forwarded-Host",
            "x-forwarded-host",
            "X-FORWARDED-FOR",
            "X-Forwarded-Proto",
            "X-Forwarded-Port",
            "X-Forwarded-Prefix",
            "X-Forwarded-Server",
            " X-Forwarded-Host ",
            "X-Real-IP",
            "x-real-ip",
            "X-Original-URL",
            "x-original-url",
            "X-Rewrite-URL",
            "X-HTTP-Method-Override",
            "X-HTTP-Method",
            "X-Method-Override",
            "X-Forwarded",
            "X-Host",
            "True-Client-IP",
            "X-Envoy-Original-Path",
            "X_Forwarded_Host",
            "If_Range",
        ] {
            assert!(is_refused_file_request_header(name), "{name}");
        }
        for name in [
            "Authorization",
            "X-Custom",
            "Accept",
            "X-Proxy-Hint",
            "Proxy",
            "X-Api-Key",
            "X-Forward",
            "X-Real-IP-Hint",
            "X-Original-URL-Hint",
            "Forwarded-For",
            "x-forwardeé-",
            // Byte 6 falls inside a character: not refused, and no panic.
            "abcde\u{e9}",
            "prox\u{e9}-",
            "",
        ] {
            assert!(!is_refused_file_request_header(name), "{name}");
        }
    }

    /// The scripted servers listen on `127.0.0.1`, which a fetcher refuses
    /// unless private networks are allowed.
    fn fetcher() -> HttpSubmitInputFetcher {
        HttpSubmitInputFetcher::new(None, "system/*.rs".to_string())
            .with_trusted_providers(TrustedProviders::default().allowing_private_networks(true))
    }

    /// Builds a `dir` + A256GCM compact JWE over `plaintext`.
    fn seal(key: &[u8; 32], plaintext: &[u8]) -> String {
        let iv = [3u8; 12];
        let header = br#"{"alg":"dir","enc":"A256GCM"}"#;
        let header_b64 = B64URL.encode(header);
        let sealed = Aes256Gcm::new_from_slice(key)
            .unwrap()
            .encrypt(
                Nonce::<U12>::from_slice(&iv),
                Payload {
                    msg: plaintext,
                    aad: header_b64.as_bytes(),
                },
            )
            .unwrap();
        let (ct, tag) = sealed.split_at(sealed.len() - 16);
        format!(
            "{}..{}.{}.{}",
            header_b64,
            B64URL.encode(iv),
            B64URL.encode(ct),
            B64URL.encode(tag)
        )
    }

    #[tokio::test]
    async fn test_decrypt_file_passthrough_when_unencrypted() {
        let out = fetcher()
            .decrypt_file(b"hello".to_vec(), None)
            .await
            .unwrap();
        assert_eq!(out, b"hello");
    }

    #[test]
    fn test_err_constructs_backend_internal() {
        let err = HttpSubmitInputFetcher::err("boom");
        assert!(err.to_string().contains("boom"));
    }

    #[tokio::test]
    async fn test_build_get_no_token_succeeds() {
        let rb = fetcher()
            .build_get(
                &tenant(),
                None,
                "http://example.com/m.json",
                &[],
                false,
                &[],
            )
            .await;
        assert!(rb.is_ok());
    }

    #[tokio::test]
    async fn test_build_get_requires_token_without_provider_errors() {
        let result = fetcher()
            .build_get(
                &tenant(),
                None,
                "http://example.com/file.ndjson",
                &[],
                true,
                &["http://example.com/.well-known/smart-configuration".to_string()],
            )
            .await;
        let err = result.unwrap_err();
        assert!(err.to_string().contains("no outbound auth is configured"));
    }

    /// A token source that records the destination and the submission owner
    /// it was asked for and answers with a fixed verdict.
    struct RecordingProvider {
        destinations: std::sync::Mutex<Vec<String>>,
        owners: std::sync::Mutex<Vec<Option<String>>>,
        verdict: Result<String, FileTokenError>,
    }

    #[async_trait]
    impl FileTokenProvider for RecordingProvider {
        async fn token(
            &self,
            _tenant: &TenantId,
            owner: Option<&str>,
            _oauth_metadata_urls: &[String],
            _scope: &str,
            destination: &str,
        ) -> Result<String, FileTokenError> {
            self.destinations
                .lock()
                .unwrap()
                .push(destination.to_string());
            self.owners.lock().unwrap().push(owner.map(str::to_string));
            self.verdict.clone()
        }
    }

    fn fetcher_with(
        verdict: Result<String, FileTokenError>,
    ) -> (HttpSubmitInputFetcher, Arc<RecordingProvider>) {
        let provider = Arc::new(RecordingProvider {
            destinations: std::sync::Mutex::new(Vec::new()),
            owners: std::sync::Mutex::new(Vec::new()),
            verdict,
        });
        let fetcher = HttpSubmitInputFetcher::new(
            Some(provider.clone() as Arc<dyn FileTokenProvider>),
            "system/*.rs".to_string(),
        )
        .with_trusted_providers(TrustedProviders::default().allowing_private_networks(true));
        (fetcher, provider)
    }

    #[tokio::test]
    async fn test_build_get_asks_the_provider_for_the_request_url() {
        let (fetcher, provider) = fetcher_with(Ok("tok".to_string()));
        let rb = fetcher
            .build_get(
                &tenant(),
                None,
                "http://files.example.org/file.ndjson?sig=SECRET",
                &[],
                true,
                &["http://idp.example.org/.well-known/smart-configuration".to_string()],
            )
            .await
            .expect("a bearer is attached");
        let request = rb.build().unwrap();
        assert_eq!(
            request.headers()[header::AUTHORIZATION].to_str().unwrap(),
            "Bearer tok"
        );
        assert_eq!(
            *provider.destinations.lock().unwrap(),
            vec!["http://files.example.org/file.ndjson?sig=SECRET".to_string()],
            "the provider sees the full request URL, not a redacted copy"
        );
    }

    #[tokio::test]
    async fn test_build_get_fails_with_the_providers_reason_and_a_redacted_url() {
        let (fetcher, _) = fetcher_with(Err(FileTokenError::UntrustedDestination {
            destination: "http://files.example.org".to_string(),
            token_origin: "http://idp.example.org".to_string(),
        }));
        let err = fetcher
            .build_get(
                &tenant(),
                None,
                "http://files.example.org/file.ndjson?sig=SECRET",
                &[],
                true,
                &["http://idp.example.org/.well-known/smart-configuration".to_string()],
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("the token is withheld from http://files.example.org"),
            "{err}"
        );
        assert!(err.contains("HFS_BULK_SUBMIT_TRUSTED_PROVIDERS"), "{err}");
        assert!(!err.contains("SECRET"), "{err}");
    }

    #[tokio::test]
    async fn test_build_get_hands_the_submission_owner_to_the_provider() {
        let (fetcher, provider) = fetcher_with(Ok("tok".to_string()));
        let _request = fetcher
            .build_get(
                &tenant(),
                Some("client-a"),
                "http://files.example.org/file.ndjson",
                &[],
                true,
                &["http://idp.example.org/.well-known/smart-configuration".to_string()],
            )
            .await
            .expect("a bearer is attached");
        assert_eq!(
            *provider.owners.lock().unwrap(),
            vec![Some("client-a".to_string())]
        );
    }

    #[tokio::test]
    async fn test_build_get_names_the_restricted_location_and_the_owner() {
        let (fetcher, _) = fetcher_with(Err(FileTokenError::UnboundClient {
            location: "http://files.example.org/org-a".to_string(),
            client: Some("client-b".to_string()),
        }));
        let err = fetcher
            .build_get(
                &tenant(),
                Some("client-b"),
                "http://files.example.org/org-a/file.ndjson?sig=SECRET",
                &[],
                true,
                &["http://idp.example.org/.well-known/smart-configuration".to_string()],
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("http://files.example.org/org-a"), "{err}");
        assert!(err.contains("client-b"), "{err}");
        assert!(err.contains("HFS_BULK_SUBMIT_PROVIDER_CLIENTS"), "{err}");
        assert!(!err.contains("SECRET"), "{err}");
    }

    #[tokio::test]
    async fn test_file_size_without_a_token_is_best_effort() {
        let (fetcher, provider) =
            fetcher_with(Err(FileTokenError::Unavailable("down".to_string())));
        let size = fetcher
            .file_size(
                &tenant(),
                None,
                "http://127.0.0.1:1/file.ndjson",
                &[],
                true,
                &["http://127.0.0.1:1/.well-known/smart-configuration".to_string()],
            )
            .await
            .expect("a refused token is not a fetch error");
        assert_eq!(size, None);
        assert_eq!(
            *provider.destinations.lock().unwrap(),
            vec!["http://127.0.0.1:1/file.ndjson".to_string()]
        );
    }

    #[tokio::test]
    async fn test_build_get_applies_provider_headers() {
        // Provider headers are applied even on the anonymous path.
        let headers = vec![("X-Custom".to_string(), "value".to_string())];
        let rb = fetcher()
            .build_get(
                &tenant(),
                None,
                "http://example.com/m.json",
                &headers,
                false,
                &[],
            )
            .await;
        assert!(rb.is_ok());
    }

    /// Serves one chunked NDJSON response: the first line, then (only after
    /// `release` fires) the second line and the terminating chunk. A buffering
    /// fetcher cannot hand back a reader until the body completes, so it would
    /// deadlock here — which the surrounding timeout turns into a failure.
    async fn serve_two_chunks(release: tokio::sync::oneshot::Receiver<()>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            // Drain the request head so the client's write completes.
            let mut req = Vec::new();
            let mut buf = [0u8; 1024];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match sock.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
            let head = b"HTTP/1.1 200 OK\r\nContent-Type: application/fhir+ndjson\r\n\
                         Transfer-Encoding: chunked\r\n\r\n";
            sock.write_all(head).await.unwrap();

            let line1 = "{\"resourceType\":\"Patient\",\"id\":\"1\"}\n";
            sock.write_all(format!("{:x}\r\n{line1}\r\n", line1.len()).as_bytes())
                .await
                .unwrap();
            sock.flush().await.unwrap();

            // Hold the body open until the test has consumed line 1.
            let _ = release.await;

            let line2 = "{\"resourceType\":\"Patient\",\"id\":\"2\"}\n";
            sock.write_all(format!("{:x}\r\n{line2}\r\n", line2.len()).as_bytes())
                .await
                .unwrap();
            sock.write_all(b"0\r\n\r\n").await.unwrap();
            sock.flush().await.unwrap();
        });
        format!("http://{addr}/file.ndjson")
    }

    #[tokio::test]
    async fn test_open_file_stream_yields_lines_before_body_completes() {
        use tokio::io::AsyncBufReadExt;

        let (release, wait) = tokio::sync::oneshot::channel();
        let url = serve_two_chunks(wait).await;
        let fetcher = fetcher();

        let (reader, _len) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            fetcher.open_file_stream(&tenant(), None, &url, &[], false, &[], None),
        )
        .await
        .expect("open_file_stream must not wait for the whole body")
        .expect("fetch succeeds");

        let mut lines = reader.lines();
        let first = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
            .await
            .expect("first line must arrive before the body completes")
            .unwrap()
            .unwrap();
        assert!(first.contains("\"id\":\"1\""));

        // Let the server finish; the rest of the stream must follow.
        release.send(()).unwrap();
        let second = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
            .await
            .expect("second line arrives")
            .unwrap()
            .unwrap();
        assert!(second.contains("\"id\":\"2\""));
        assert!(lines.next_line().await.unwrap().is_none());
    }

    /// One scripted HTTP/1.1 response, served on its own connection.
    #[derive(Clone)]
    struct Scripted {
        status: &'static str,
        headers: Vec<String>,
        body: Vec<u8>,
        /// Close the connection after this many body bytes, short of the
        /// advertised Content-Length: the client sees a broken body.
        cut_after: Option<usize>,
    }

    impl Scripted {
        fn ok(body: &[u8]) -> Self {
            Self {
                status: "200 OK",
                headers: Vec::new(),
                body: body.to_vec(),
                cut_after: None,
            }
        }

        fn header(mut self, line: impl Into<String>) -> Self {
            self.headers.push(line.into());
            self
        }

        fn cut(mut self, after: usize) -> Self {
            self.cut_after = Some(after);
            self
        }
    }

    type Requests = Arc<std::sync::Mutex<Vec<String>>>;

    /// Serves `script` one response per connection, in order, repeating the
    /// last one; records every request head, lowercased. Returns the base URL.
    async fn scripted_server(script: Vec<Scripted>) -> (String, Requests) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests: Requests = Arc::default();
        let seen = Arc::clone(&requests);
        tokio::spawn(async move {
            let mut served = 0usize;
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                seen.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&head).to_ascii_lowercase());
                let step = script[served.min(script.len() - 1)].clone();
                served += 1;

                // A `Transfer-Encoding: chunked` header line frames the body
                // as one chunk instead of with a Content-Length; a cut then
                // withholds the terminating chunk.
                let chunked = step
                    .headers
                    .iter()
                    .any(|line| line.eq_ignore_ascii_case("transfer-encoding: chunked"));
                let mut response = format!("HTTP/1.1 {}\r\n", step.status);
                for line in &step.headers {
                    response.push_str(line);
                    response.push_str("\r\n");
                }
                if !chunked {
                    response.push_str(&format!("Content-Length: {}\r\n", step.body.len()));
                }
                response.push_str("Connection: close\r\n\r\n");
                let sent = step.cut_after.unwrap_or(step.body.len());
                let _ = sock.write_all(response.as_bytes()).await;
                if chunked && !step.body.is_empty() {
                    let _ = sock
                        .write_all(format!("{:x}\r\n", step.body.len()).as_bytes())
                        .await;
                }
                let _ = sock.write_all(&step.body[..sent]).await;
                if chunked && step.cut_after.is_none() {
                    let tail: &[u8] = if step.body.is_empty() {
                        b"0\r\n\r\n"
                    } else {
                        b"\r\n0\r\n\r\n"
                    };
                    let _ = sock.write_all(tail).await;
                }
                let _ = sock.flush().await;
                let _ = sock.shutdown().await;
            }
        });
        (format!("http://{addr}"), requests)
    }

    fn ndjson_patients(n: usize) -> Vec<u8> {
        (0..n)
            .map(|i| {
                format!(
                    "{{\"resourceType\":\"Patient\",\"id\":\"p{i}\",\"n\":{}}}\n",
                    i * 7919
                )
            })
            .collect::<String>()
            .into_bytes()
    }

    fn quick_fetcher() -> HttpSubmitInputFetcher {
        fetcher().with_retry_policy(3, Duration::from_millis(10))
    }

    /// As [`quick_fetcher`], trusting `base_url`, so that a failure reads
    /// with its detail.
    fn quick_fetcher_at(base_url: &str) -> HttpSubmitInputFetcher {
        trusting(base_url).with_retry_policy(3, Duration::from_millis(10))
    }

    /// Reads a whole file through `open_file_stream`, bounded in time.
    async fn read_file(
        fetcher: &HttpSubmitInputFetcher,
        url: &str,
        key: Option<&Value>,
    ) -> (std::io::Result<Vec<u8>>, Option<u64>) {
        use tokio::io::AsyncReadExt;

        let (mut reader, len) = tokio::time::timeout(
            Duration::from_secs(10),
            fetcher.open_file_stream(&tenant(), None, url, &[], false, &[], key),
        )
        .await
        .expect("open_file_stream answers")
        .expect("file opens");
        let mut out = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(10), reader.read_to_end(&mut out))
            .await
            .expect("the read ends instead of hanging");
        (read.map(|_| out), len)
    }

    #[tokio::test]
    async fn test_a_cut_body_resumes_with_range_and_if_range() {
        let full = ndjson_patients(40);
        let cut = full.len() / 2 + 3; // mid-line on purpose
        let (base, requests) = scripted_server(vec![
            Scripted::ok(&full).header("ETag: \"v1\"").cut(cut),
            Scripted {
                status: "206 Partial Content",
                headers: vec![format!(
                    "Content-Range: bytes {cut}-{}/{}",
                    full.len() - 1,
                    full.len()
                )],
                body: full[cut..].to_vec(),
                cut_after: None,
            },
        ])
        .await;

        let (read, len) =
            read_file(&quick_fetcher_at(&base), &format!("{base}/f.ndjson"), None).await;
        assert_eq!(read.expect("the resumed read completes"), full);
        assert_eq!(len, Some(full.len() as u64));

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[1].contains(&format!("range: bytes={cut}-")),
            "{}",
            requests[1]
        );
        assert!(requests[1].contains("if-range: \"v1\""), "{}", requests[1]);
        assert!(
            requests[1].contains("accept-encoding: identity"),
            "{}",
            requests[1]
        );
    }

    #[tokio::test]
    async fn test_a_server_ignoring_range_is_skipped_to_the_cut() {
        let full = ndjson_patients(40);
        let cut = full.len() / 3;
        let (base, requests) =
            scripted_server(vec![Scripted::ok(&full).cut(cut), Scripted::ok(&full)]).await;

        let (read, _) =
            read_file(&quick_fetcher_at(&base), &format!("{base}/f.ndjson"), None).await;
        assert_eq!(
            read.expect("the re-read completes"),
            full,
            "no line twice, none lost"
        );
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            !requests[1].contains("if-range"),
            "no validator was offered"
        );
    }

    #[tokio::test]
    async fn test_a_changed_file_is_not_spliced() {
        let full = ndjson_patients(40);
        let cut = full.len() / 2;
        let (base, _) = scripted_server(vec![
            Scripted::ok(&full).header("ETag: \"v1\"").cut(cut),
            // If-Range did not match: the server sends the new file whole.
            Scripted::ok(&ndjson_patients(41)).header("ETag: \"v2\""),
        ])
        .await;

        let (read, _) =
            read_file(&quick_fetcher_at(&base), &format!("{base}/f.ndjson"), None).await;
        let err = read.expect_err("a changed file must fail, not splice");
        assert!(
            err.to_string().contains("changed between requests"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn test_a_body_that_keeps_breaking_fails_with_a_redacted_url() {
        let full = ndjson_patients(40);
        let (base, requests) = scripted_server(vec![Scripted::ok(&full).cut(full.len() / 2)]).await;
        let fetcher = trusting(&base).with_retry_policy(2, Duration::from_millis(10));

        let url = format!("{base}/f.ndjson?X-Amz-Signature=secret123");
        let (read, _) = read_file(&fetcher, &url, None).await;
        let err = read.expect_err("the file cannot be completed").to_string();
        assert!(err.contains("gave up after"), "{err}");
        assert!(err.contains("[redacted]"), "{err}");
        assert!(
            !err.contains("secret123"),
            "the signature must not leak: {err}"
        );
        assert_eq!(
            requests.lock().unwrap().len(),
            3,
            "first GET plus two retries"
        );
    }

    #[tokio::test]
    async fn test_a_gzip_body_is_decoded_and_reports_no_length() {
        use std::io::Write;

        let full = ndjson_patients(200);
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&full).unwrap();
        let gz = encoder.finish().unwrap();
        let (base, requests) =
            scripted_server(vec![Scripted::ok(&gz).header("Content-Encoding: gzip")]).await;

        let (read, len) =
            read_file(&quick_fetcher_at(&base), &format!("{base}/f.ndjson"), None).await;
        assert_eq!(read.expect("decoded"), full);
        assert_eq!(
            len, None,
            "a compressed Content-Length is not the ingested size"
        );
        assert!(requests.lock().unwrap()[0].contains("accept-encoding: gzip"));
    }

    #[tokio::test]
    async fn test_a_cut_gzip_body_is_not_resumed_with_range() {
        use std::io::Write;

        let full = ndjson_patients(5000);
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&full).unwrap();
        let gz = encoder.finish().unwrap();
        let (base, requests) = scripted_server(vec![
            Scripted::ok(&gz)
                .header("Content-Encoding: gzip")
                .cut(gz.len() / 2),
        ])
        .await;

        let (read, _) =
            read_file(&quick_fetcher_at(&base), &format!("{base}/f.ndjson"), None).await;
        let err = read.expect_err("a cut gzip body fails").to_string();
        assert!(err.contains("gzip-encoded"), "{err}");
        let requests = requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            1,
            "no ranged request against an encoded body"
        );
    }

    #[tokio::test]
    async fn test_a_cut_encrypted_file_is_refetched_whole() {
        let key = [7u8; 32];
        let plaintext = ndjson_patients(20);
        let compact = seal(&key, &plaintext).into_bytes();
        let enc_key = json!({"coding": {"code": "jwe"}, "value": B64URL.encode(key)});
        let (base, requests) = scripted_server(vec![
            Scripted::ok(&compact).cut(compact.len() / 2),
            Scripted::ok(&compact),
        ])
        .await;

        let (read, len) = read_file(
            &quick_fetcher(),
            &format!("{base}/f.ndjson.jwe"),
            Some(&enc_key),
        )
        .await;
        assert_eq!(read.expect("decrypted"), plaintext);
        assert_eq!(len, Some(plaintext.len() as u64));
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(!requests[1].contains("range:"), "a JWE is re-fetched whole");
    }

    /// Runs `work` beside a 2 ms ticker on the same runtime and returns the
    /// longest the ticker went between two ticks.
    async fn longest_stall<T>(work: impl std::future::Future<Output = T>) -> (T, Duration) {
        let longest = Arc::new(std::sync::Mutex::new(Duration::ZERO));
        let seen = Arc::clone(&longest);
        let ticker = tokio::spawn(async move {
            let mut last = std::time::Instant::now();
            loop {
                tokio::time::sleep(Duration::from_millis(2)).await;
                let now = std::time::Instant::now();
                let mut longest = seen.lock().unwrap();
                *longest = (*longest).max(now - last);
                last = now;
            }
        });
        // The ticker starts its first interval before the work begins.
        tokio::task::yield_now().await;
        let out = work.await;
        // A stall that lasted until the work returned is recorded by the
        // tick that follows it.
        tokio::time::sleep(Duration::from_millis(20)).await;
        ticker.abort();
        let stall = *longest.lock().unwrap();
        (out, stall)
    }

    #[tokio::test]
    async fn test_decrypting_a_large_file_does_not_stall_the_runtime() {
        let key = [7u8; 32];
        let plaintext = vec![b'a'; 8 * 1024 * 1024];
        let compact = seal(&key, &plaintext).into_bytes();
        let enc_key = json!({"coding": {"code": "jwe"}, "value": B64URL.encode(key)});
        let f = fetcher();
        let keys = f.resolve_keys(Some(&enc_key)).unwrap().expect("a key set");

        let started = std::time::Instant::now();
        jwe::decrypt_with_limit(&compact, &keys, u64::MAX).expect("decrypts on this thread");
        let on_this_thread = started.elapsed();

        let (out, stall) = longest_stall(f.decrypt_file(compact, Some(&keys))).await;
        assert_eq!(out.expect("decrypted").len(), plaintext.len());
        let allowed = (on_this_thread / 2).max(Duration::from_millis(100));
        assert!(
            stall < allowed,
            "the runtime thread stalled for {stall:?} while a file that takes \
             {on_this_thread:?} to decrypt was decrypted"
        );
    }

    #[tokio::test]
    async fn test_a_failed_decrypt_off_the_runtime_keeps_its_reason() {
        let compact = seal(&[7u8; 32], b"{}\n").into_bytes();
        let f = fetcher();
        let wrong = json!({"value": B64URL.encode([9u8; 32])});
        let keys = f.resolve_keys(Some(&wrong)).unwrap();
        let on_this_thread =
            jwe::decrypt_with_limit(&compact, keys.as_ref().unwrap(), u64::MAX).unwrap_err();

        let err = f.decrypt_file(compact, keys.as_ref()).await.unwrap_err();
        assert_eq!(err, on_this_thread);
    }

    #[tokio::test]
    async fn test_a_server_error_on_an_encrypted_refetch_is_retried() {
        let key = [7u8; 32];
        let plaintext = ndjson_patients(20);
        let compact = seal(&key, &plaintext).into_bytes();
        let enc_key = json!({"coding": {"code": "jwe"}, "value": B64URL.encode(key)});
        let (base, requests) = scripted_server(vec![
            Scripted::ok(&compact).cut(compact.len() / 2),
            Scripted {
                status: "503 Service Unavailable",
                ..Scripted::ok(b"busy")
            },
            Scripted::ok(&compact),
        ])
        .await;

        let (read, _) = read_file(
            &quick_fetcher(),
            &format!("{base}/f.ndjson.jwe"),
            Some(&enc_key),
        )
        .await;
        assert_eq!(read.expect("decrypted"), plaintext);
        assert_eq!(requests.lock().unwrap().len(), 3);
    }

    /// A `206` for `full[first..end]`, stating the complete length.
    fn partial(full: &[u8], first: usize, end: usize) -> Scripted {
        Scripted {
            status: "206 Partial Content",
            headers: vec![format!(
                "Content-Range: bytes {first}-{}/{}",
                end - 1,
                full.len()
            )],
            body: full[first..end].to_vec(),
            cut_after: None,
        }
    }

    #[tokio::test]
    async fn test_a_short_206_is_followed_by_another_range_request() {
        let full = ndjson_patients(40);
        let cut = full.len() / 3;
        let short_end = 2 * full.len() / 3;
        let (base, requests) = scripted_server(vec![
            Scripted::ok(&full).header("ETag: \"v1\"").cut(cut),
            // A well-framed 206 that stops short of the file.
            partial(&full, cut, short_end),
            partial(&full, short_end, full.len()),
        ])
        .await;

        let (read, _) =
            read_file(&quick_fetcher_at(&base), &format!("{base}/f.ndjson"), None).await;
        assert_eq!(read.expect("the file is completed, not truncated"), full);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(
            requests[2].contains(&format!("range: bytes={short_end}-")),
            "{}",
            requests[2]
        );
    }

    #[tokio::test]
    async fn test_a_resent_file_shorter_than_the_offset_fails() {
        let full = ndjson_patients(40);
        let cut = full.len() / 2;
        let (base, _) = scripted_server(vec![
            Scripted::ok(&full).cut(cut),
            // Range ignored, and no Content-Length to compare: the resend
            // simply ends before the already-delivered offset.
            Scripted::ok(&full[..cut / 2]).header("Transfer-Encoding: chunked"),
        ])
        .await;

        let (read, _) =
            read_file(&quick_fetcher_at(&base), &format!("{base}/f.ndjson"), None).await;
        let err = read
            .expect_err("a shrunken resend must not end the file")
            .to_string();
        assert!(err.contains("resent shorter"), "{err}");
        assert!(err.contains("gave up after"), "{err}");
    }

    #[tokio::test]
    async fn test_a_compressed_server_error_on_resume_is_retried() {
        let full = ndjson_patients(40);
        let cut = full.len() / 2;
        let (base, requests) = scripted_server(vec![
            Scripted::ok(&full).header("ETag: \"v1\"").cut(cut),
            Scripted {
                status: "503 Service Unavailable",
                ..Scripted::ok(b"\x1f\x8b not really gzip")
            }
            .header("Content-Encoding: gzip"),
            partial(&full, cut, full.len()),
        ])
        .await;

        let (read, _) =
            read_file(&quick_fetcher_at(&base), &format!("{base}/f.ndjson"), None).await;
        assert_eq!(read.expect("the 503 is transient"), full);
        assert_eq!(requests.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn test_a_416_at_the_complete_length_ends_the_file() {
        let full = ndjson_patients(40);
        let (base, requests) = scripted_server(vec![
            // Every byte arrives, but the terminating chunk never does.
            Scripted::ok(&full)
                .header("Transfer-Encoding: chunked")
                .cut(full.len()),
            Scripted {
                status: "416 Range Not Satisfiable",
                ..Scripted::ok(b"")
            }
            .header(format!("Content-Range: bytes */{}", full.len())),
        ])
        .await;

        let (read, _) =
            read_file(&quick_fetcher_at(&base), &format!("{base}/f.ndjson"), None).await;
        assert_eq!(read.expect("the file was complete"), full);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[1].contains(&format!("range: bytes={}-", full.len())),
            "{}",
            requests[1]
        );
    }

    #[tokio::test]
    async fn test_a_200_with_the_same_etag_after_if_range_is_skipped_to_the_cut() {
        let full = ndjson_patients(40);
        let cut = full.len() / 3;
        let (base, requests) = scripted_server(vec![
            Scripted::ok(&full).header("ETag: \"v1\"").cut(cut),
            // Same validator: the server just does not do Range.
            Scripted::ok(&full).header("ETag: \"v1\""),
        ])
        .await;

        let (read, _) =
            read_file(&quick_fetcher_at(&base), &format!("{base}/f.ndjson"), None).await;
        assert_eq!(read.expect("the re-read completes"), full);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].contains("if-range: \"v1\""), "{}", requests[1]);
    }

    #[tokio::test]
    async fn test_manifest_errors_do_not_leak_the_query_string() {
        // A port nothing listens on: the GET fails to connect.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let url = format!("http://127.0.0.1:{port}/manifest.json?sig=secret123");
        let err = fetcher()
            .fetch_manifest(&tenant(), None, &url, &[], &[], None)
            .await
            .expect_err("nothing listens")
            .to_string();
        assert!(err.contains("[redacted]"), "{err}");
        assert!(
            !err.contains("secret123"),
            "the signature must not leak: {err}"
        );
    }

    /// The error text of a refused or failed `open_file_stream`; the reader
    /// in the `Ok` arm has no `Debug`, so `expect_err` cannot be used.
    fn stream_err(
        result: StorageResult<(Box<dyn AsyncBufRead + Send + Unpin>, Option<u64>)>,
    ) -> String {
        match result {
            Err(e) => e.to_string(),
            Ok(_) => panic!("expected the file stream to be refused"),
        }
    }

    fn trusting(base_url: &str) -> HttpSubmitInputFetcher {
        fetcher().with_trusted_providers(TrustedProviders::parse([base_url]).unwrap())
    }

    #[tokio::test]
    async fn test_a_url_outside_the_trusted_providers_is_refused_before_any_request() {
        let (base, requests) = scripted_server(vec![Scripted::ok(b"{}")]).await;
        let fetcher = fetcher()
            .with_trusted_providers(TrustedProviders::parse(["https://provider.example"]).unwrap());

        let err = fetcher
            .fetch_manifest(
                &tenant(),
                None,
                &format!("{base}/manifest.json?sig=secret123"),
                &[],
                &[],
                None,
            )
            .await
            .expect_err("an unlisted origin is refused")
            .to_string();
        assert!(err.contains("HFS_BULK_SUBMIT_TRUSTED_PROVIDERS"), "{err}");
        assert!(!err.contains("secret123"), "{err}");

        let err = stream_err(
            fetcher
                .open_file_stream(
                    &tenant(),
                    None,
                    &format!("{base}/file.ndjson"),
                    &[],
                    false,
                    &[],
                    None,
                )
                .await,
        );
        assert!(err.contains("HFS_BULK_SUBMIT_TRUSTED_PROVIDERS"), "{err}");
        assert_eq!(
            fetcher
                .file_size(
                    &tenant(),
                    None,
                    &format!("{base}/file.ndjson"),
                    &[],
                    false,
                    &[]
                )
                .await
                .unwrap(),
            None
        );
        assert!(requests.lock().unwrap().is_empty(), "no request was sent");
    }

    #[tokio::test]
    async fn test_a_private_address_is_refused_without_trusted_providers() {
        let (base, requests) = scripted_server(vec![Scripted::ok(br#"{"output":[]}"#)]).await;
        let port = base.rsplit(':').next().unwrap();
        let fetcher = HttpSubmitInputFetcher::new(None, "system/*.rs".to_string());

        let err = fetcher
            .fetch_manifest(
                &tenant(),
                None,
                &format!("{base}/manifest.json?sig=secret123"),
                &[],
                &[],
                None,
            )
            .await
            .expect_err("a literal loopback address is refused")
            .to_string();
        assert!(err.contains("is not a permitted destination"), "{err}");
        assert!(!err.contains("secret123"), "{err}");
        for url in [
            "http://169.254.169.254/latest/meta-data/".to_string(),
            "http://[::ffff:10.0.0.1]/file.ndjson".to_string(),
            format!("{base}/file.ndjson"),
        ] {
            let err = stream_err(
                fetcher
                    .open_file_stream(&tenant(), None, &url, &[], false, &[], None)
                    .await,
            );
            assert!(
                err.contains("is not a permitted destination"),
                "{url}: {err}"
            );
        }
        assert_eq!(
            fetcher
                .file_size(
                    &tenant(),
                    None,
                    &format!("{base}/file.ndjson"),
                    &[],
                    false,
                    &[]
                )
                .await
                .unwrap(),
            None
        );

        // A name that resolves to loopback is refused when the client
        // connects, and is not retried. The submitter is not told why.
        let named = format!("http://localhost:{port}/file.ndjson");
        let err = stream_err(
            fetcher
                .open_file_stream(&tenant(), None, &named, &[], false, &[], None)
                .await,
        );
        assert!(!err.contains("is not a permitted destination"), "{err}");
        assert!(err.contains("the reason is in the server log"), "{err}");
        assert!(requests.lock().unwrap().is_empty(), "no request was sent");

        fetcher
            .with_trusted_providers(TrustedProviders::default().allowing_private_networks(true))
            .fetch_manifest(
                &tenant(),
                None,
                &format!("{base}/manifest.json"),
                &[],
                &[],
                None,
            )
            .await
            .expect("private networks allowed");
    }

    /// The receipt of a failed file fetch with the host name taken out, so
    /// two hosts can be compared.
    fn receipt_without_host(error: &str, host: &str) -> String {
        assert!(error.contains(host), "{error}");
        error.replace(host, "HOST")
    }

    #[tokio::test]
    async fn test_a_name_that_resolves_inward_reads_like_a_name_that_does_not_resolve() {
        const INWARD: &str = "localhost";
        const UNRESOLVABLE: &str = "no-such-host.invalid";
        let (base, requests) = scripted_server(vec![Scripted::ok(b"{}")]).await;
        let port = base.rsplit(':').next().unwrap();
        let fetcher = HttpSubmitInputFetcher::new(None, "system/*.rs".to_string())
            .with_retry_policy(1, Duration::from_millis(10));
        let key = json!({"coding": {"code": "jwe"}, "value": B64URL.encode([7u8; 32])});

        for encryption_key in [None, Some(&key)] {
            let mut receipts = Vec::new();
            for host in [INWARD, UNRESOLVABLE] {
                let url = format!("http://{host}:{port}/file.ndjson?sig=secret123");
                let err = tokio::time::timeout(
                    Duration::from_secs(60),
                    fetcher.open_file_stream(
                        &tenant(),
                        None,
                        &url,
                        &[],
                        false,
                        &[],
                        encryption_key,
                    ),
                )
                .await
                .expect("the fetch fails instead of hanging");
                let err = stream_err(err);
                assert!(!err.contains("permitted destination"), "{err}");
                assert!(!err.contains("dns error"), "{err}");
                assert!(!err.contains("secret123"), "{err}");
                assert!(err.contains("the reason is in the server log"), "{err}");
                receipts.push(receipt_without_host(&err, host));
            }
            assert_eq!(receipts[0], receipts[1]);
        }
        assert!(requests.lock().unwrap().is_empty(), "no request was sent");
    }

    #[tokio::test]
    async fn test_a_redirect_to_an_untrusted_origin_is_not_followed() {
        let (elsewhere, elsewhere_requests) = scripted_server(vec![Scripted::ok(b"{}")]).await;
        let redirect = Scripted {
            status: "302 Found",
            headers: vec![format!("Location: {elsewhere}/manifest.json")],
            body: Vec::new(),
            cut_after: None,
        };
        let (base, _) = scripted_server(vec![redirect]).await;

        let err = trusting(&base)
            .fetch_manifest(
                &tenant(),
                None,
                &format!("{base}/manifest.json"),
                &[],
                &[],
                None,
            )
            .await
            .expect_err("the redirect is not followed")
            .to_string();
        assert!(err.contains("HFS_BULK_SUBMIT_TRUSTED_PROVIDERS"), "{err}");
        assert!(
            elsewhere_requests.lock().unwrap().is_empty(),
            "the unlisted origin was never contacted"
        );
    }

    #[tokio::test]
    async fn test_the_status_of_a_failed_fetch_reaches_the_submitter_only_with_trusted_providers() {
        let unavailable = || Scripted {
            status: "503 Service Unavailable",
            headers: Vec::new(),
            body: Vec::new(),
            cut_after: None,
        };
        let (base, _) = scripted_server(vec![unavailable()]).await;
        let url = format!("{base}/manifest.json?sig=secret123");

        let withheld = fetcher()
            .fetch_manifest(&tenant(), None, &url, &[], &[], None)
            .await
            .expect_err("503")
            .to_string();
        assert!(!withheld.contains("HTTP 503"), "{withheld}");
        assert!(
            withheld.contains("the reason is in the server log"),
            "{withheld}"
        );
        assert!(withheld.contains("[redacted]"), "{withheld}");
        assert!(!withheld.contains("secret123"), "{withheld}");

        let shown = trusting(&base)
            .fetch_manifest(&tenant(), None, &url, &[], &[], None)
            .await
            .expect_err("503")
            .to_string();
        assert!(shown.contains("HTTP 503"), "{shown}");
        assert!(!shown.contains("secret123"), "{shown}");

        // A 200 that is not a manifest: the parse error quotes scalar
        // content, so it is withheld the same way.
        for body in [
            &b"\"internal-secret-value-42\""[..],
            b"hello plain text",
            b"{\"status\":\"ok\"}",
        ] {
            let (base, _) = scripted_server(vec![Scripted::ok(body)]).await;
            let url = format!("{base}/manifest.json?sig=secret123");
            let withheld = fetcher()
                .fetch_manifest(&tenant(), None, &url, &[], &[], None)
                .await
                .expect_err("not a manifest")
                .to_string();
            assert!(!withheld.contains("internal-secret-value-42"), "{withheld}");
            assert!(!withheld.contains("parsing manifest"), "{withheld}");
            assert!(
                withheld.contains("the reason is in the server log"),
                "{withheld}"
            );
            let shown = trusting(&base)
                .fetch_manifest(&tenant(), None, &url, &[], &[], None)
                .await
                .expect_err("not a manifest")
                .to_string();
            assert!(shown.contains("parsing manifest"), "{shown}");
            assert!(!shown.contains("secret123"), "{shown}");
        }

        let (base, _) = scripted_server(vec![unavailable()]).await;
        let url = format!("{base}/file.ndjson");
        let withheld = stream_err(
            fetcher()
                .open_file_stream(&tenant(), None, &url, &[], false, &[], None)
                .await,
        );
        assert!(!withheld.contains("HTTP 503"), "{withheld}");
        let shown = stream_err(
            trusting(&base)
                .open_file_stream(&tenant(), None, &url, &[], false, &[], None)
                .await,
        );
        assert!(shown.contains("HTTP 503"), "{shown}");
    }

    /// What a body was, as opposed to whether it arrived, is as much an
    /// answer of the address as its status: each such failure reads as the
    /// fixed sentence without trusted providers and with its detail with them.
    #[tokio::test]
    async fn test_what_was_wrong_with_a_body_reaches_the_submitter_only_with_trusted_providers() {
        const WITHHELD: &str = "the reason is in the server log";
        let key = [7u8; 32];
        let enc_key = json!({"coding": {"code": "jwe"}, "value": B64URL.encode(key)});
        let other_key = json!({"coding": {"code": "jwe"}, "value": B64URL.encode([9u8; 32])});

        // A manifest above its ceiling.
        for trusted in [false, true] {
            let (base, _) = scripted_server(vec![Scripted::ok(&vec![b'x'; 4096])]).await;
            let f = if trusted { trusting(&base) } else { fetcher() };
            let err = f
                .with_body_limits(1024, DEFAULT_MAX_ENCRYPTED_FILE_BYTES)
                .fetch_manifest(
                    &tenant(),
                    None,
                    &format!("{base}/manifest.json"),
                    &[],
                    &[],
                    None,
                )
                .await
                .expect_err("above the ceiling")
                .to_string();
            assert_eq!(err.contains("ceiling"), trusted, "{err}");
            assert_eq!(err.contains(WITHHELD), !trusted, "{err}");
        }

        // An encrypted manifest the supplied key does not open.
        for trusted in [false, true] {
            let sealed = seal(&key, br#"{"output":[]}"#);
            let (base, _) = scripted_server(vec![Scripted::ok(sealed.as_bytes())]).await;
            let f = if trusted { trusting(&base) } else { fetcher() };
            let err = f
                .fetch_manifest(
                    &tenant(),
                    None,
                    &format!("{base}/manifest.json"),
                    &[],
                    &[],
                    Some(&other_key),
                )
                .await
                .expect_err("the wrong key")
                .to_string();
            assert_eq!(err.contains("decrypting manifest"), trusted, "{err}");
            assert_eq!(err.contains(WITHHELD), !trusted, "{err}");
        }

        // A file that is not the JWE its key promises, one that is a JWE the
        // key does not open, and one in an encoding that was not asked for.
        let sealed = seal(&key, b"{}\n");
        let cases: [(Scripted, Option<&Value>, &str); 3] = [
            (
                Scripted::ok(b"\"internal-secret-value-42\""),
                Some(&enc_key),
                "not a JWE",
            ),
            (
                Scripted::ok(sealed.as_bytes()),
                Some(&other_key),
                "decrypting file",
            ),
            (
                Scripted::ok(b"x").header("Content-Encoding: br"),
                None,
                "unsupported Content-Encoding",
            ),
        ];
        for (response, file_key, detail) in cases {
            for trusted in [false, true] {
                let (base, _) = scripted_server(vec![response.clone()]).await;
                let f = if trusted { trusting(&base) } else { fetcher() };
                let err = stream_err(
                    f.open_file_stream(
                        &tenant(),
                        None,
                        &format!("{base}/f.ndjson"),
                        &[],
                        false,
                        &[],
                        file_key,
                    )
                    .await,
                );
                assert_eq!(err.contains(detail), trusted, "{detail}: {err}");
                assert_eq!(err.contains(WITHHELD), !trusted, "{detail}: {err}");
            }
        }

        // A transfer that breaks mid-body and cannot be completed.
        for trusted in [false, true] {
            let full = ndjson_patients(40);
            let (base, _) = scripted_server(vec![Scripted::ok(&full).cut(full.len() / 2)]).await;
            let f = if trusted { trusting(&base) } else { fetcher() };
            let f = f.with_retry_policy(1, Duration::from_millis(10));
            let (read, _) = read_file(&f, &format!("{base}/f.ndjson"), None).await;
            let err = read.expect_err("the file cannot be completed").to_string();
            assert_eq!(err.contains("gave up after"), trusted, "{err}");
            assert_eq!(err.contains(WITHHELD), !trusted, "{err}");
        }
    }

    #[tokio::test]
    async fn test_a_manifest_above_the_ceiling_is_refused_by_its_declared_length() {
        let body = vec![b'x'; 4096];
        let (base, _) = scripted_server(vec![Scripted::ok(&body)]).await;
        let err = trusting(&base)
            .with_body_limits(1024, DEFAULT_MAX_ENCRYPTED_FILE_BYTES)
            .fetch_manifest(
                &tenant(),
                None,
                &format!("{base}/manifest.json?sig=secret123"),
                &[],
                &[],
                None,
            )
            .await
            .expect_err("4096 bytes above a 1024-byte ceiling")
            .to_string();
        assert!(err.contains("HFS_BULK_SUBMIT_MAX_MANIFEST_BYTES"), "{err}");
        assert!(err.contains("declares 4096 bytes"), "{err}");
        assert!(!err.contains("secret123"), "{err}");
    }

    /// A gzip body has no usable Content-Length and expands while it is
    /// read; the ceiling counts the decoded bytes and stops the read there.
    #[tokio::test]
    async fn test_a_gzip_manifest_is_capped_on_its_decoded_size() {
        use std::io::Write;

        let full = vec![b'x'; 200_000];
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&full).unwrap();
        let gz = encoder.finish().unwrap();
        assert!(gz.len() < 50_000, "the wire size is under the ceiling");
        let (base, _) =
            scripted_server(vec![Scripted::ok(&gz).header("Content-Encoding: gzip")]).await;
        let err = trusting(&base)
            .with_body_limits(50_000, DEFAULT_MAX_ENCRYPTED_FILE_BYTES)
            .fetch_manifest(
                &tenant(),
                None,
                &format!("{base}/manifest.json"),
                &[],
                &[],
                None,
            )
            .await
            .expect_err("200 000 decoded bytes above a 50 000-byte ceiling")
            .to_string();
        assert!(err.contains("exceeds the 50000-byte ceiling"), "{err}");
        assert!(err.contains("HFS_BULK_SUBMIT_MAX_MANIFEST_BYTES"), "{err}");
    }

    #[tokio::test]
    async fn test_an_encrypted_file_above_the_ceiling_is_refused_and_not_refetched() {
        let key = [7u8; 32];
        let plaintext = ndjson_patients(200);
        let compact = seal(&key, &plaintext).into_bytes();
        let enc_key = json!({"coding": {"code": "jwe"}, "value": B64URL.encode(key)});
        let (base, requests) = scripted_server(vec![Scripted::ok(&compact)]).await;

        let fetcher = quick_fetcher_at(&base).with_body_limits(DEFAULT_MAX_MANIFEST_BYTES, 1024);
        let err = match fetcher
            .open_file_stream(
                &tenant(),
                None,
                &format!("{base}/f.ndjson.jwe"),
                &[],
                false,
                &[],
                Some(&enc_key),
            )
            .await
        {
            Err(e) => e.to_string(),
            Ok(_) => panic!("a file above the ceiling opens no stream"),
        };
        assert!(
            err.contains("HFS_BULK_SUBMIT_MAX_ENCRYPTED_FILE_BYTES"),
            "{err}"
        );
        assert_eq!(
            requests.lock().unwrap().len(),
            1,
            "a file that is too large is not fetched again"
        );
    }

    /// A JWE body that keeps dripping bytes inside the idle read timeout
    /// fails at the wall-clock budget, naming the setting (#2726).
    #[tokio::test]
    async fn test_a_dripping_encrypted_file_fails_at_its_deadline() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request).await;
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n")
                .await;
            while socket.write_all(b"a").await.is_ok() {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        });

        let key = [7u8; 32];
        let enc_key = json!({"coding": {"code": "jwe"}, "value": B64URL.encode(key)});
        let fetcher = quick_fetcher().with_encrypted_file_fetch_timeout(Duration::from_secs(1));
        let started = std::time::Instant::now();
        let err = match fetcher
            .open_file_stream(
                &tenant(),
                None,
                &format!("http://{addr}/f.ndjson.jwe"),
                &[],
                false,
                &[],
                Some(&enc_key),
            )
            .await
        {
            Err(e) => e.to_string(),
            Ok(_) => panic!("a dripping file opens no stream"),
        };
        assert!(
            err.contains("HFS_BULK_SUBMIT_ENCRYPTED_FILE_FETCH_TIMEOUT"),
            "{err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the budget, not the idle timeout, ended the read"
        );
    }

    const SLOW_FLOOR: MinStreamRate = MinStreamRate {
        bytes_per_sec: 1024,
        window: Duration::from_secs(60),
    };

    #[test]
    fn test_rate_meter_fails_the_first_full_window_below_the_floor() {
        let mut meter = RateMeter::new(SLOW_FLOOR);
        for _ in 0..29 {
            assert_eq!(meter.record(Duration::from_secs(2), 100), Ok(()));
        }
        assert_eq!(
            meter.record(Duration::from_secs(2), 100),
            Err(BelowFloor {
                received: 3000,
                waited: Duration::from_secs(60),
            })
        );
    }

    #[test]
    fn test_rate_meter_passes_a_window_at_the_floor_and_starts_again() {
        let mut meter = RateMeter::new(SLOW_FLOOR);
        assert_eq!(meter.record(Duration::from_secs(60), 60 * 1024), Ok(()));
        assert_eq!(meter.record(Duration::from_secs(59), 0), Ok(()));
        assert_eq!(meter.record(Duration::from_secs(1), 60 * 1024), Ok(()));
    }

    #[test]
    fn test_rate_meter_gives_no_credit_for_an_earlier_fast_window() {
        let mut meter = RateMeter::new(SLOW_FLOOR);
        assert_eq!(
            meter.record(Duration::from_secs(60), 1024 * 1024 * 1024),
            Ok(())
        );
        assert_eq!(
            meter.record(Duration::from_secs(60), 100),
            Err(BelowFloor {
                received: 100,
                waited: Duration::from_secs(60),
            })
        );
    }

    #[test]
    fn test_rate_meter_measures_one_long_wait_against_its_own_length() {
        let mut meter = RateMeter::new(SLOW_FLOOR);
        assert_eq!(
            meter.record(Duration::from_secs(120), 100 * 1024),
            Err(BelowFloor {
                received: 100 * 1024,
                waited: Duration::from_secs(120),
            })
        );
        assert_eq!(meter.record(Duration::from_secs(120), 120 * 1024), Ok(()));
    }

    #[test]
    fn test_rate_meter_with_a_zero_rate_never_fails() {
        let mut meter = RateMeter::new(MinStreamRate {
            bytes_per_sec: 0,
            window: Duration::from_secs(1),
        });
        for _ in 0..10 {
            assert_eq!(meter.record(Duration::from_secs(3600), 0), Ok(()));
        }
    }

    /// A body of `chunks` chunks of `chunk_len` bytes, each arriving `every`
    /// after the one before was taken, on the tokio clock. No request is sent.
    fn paced_body(
        chunks: usize,
        chunk_len: usize,
        every: Duration,
        floor: MinStreamRate,
    ) -> ResumableBody {
        let fetcher = fetcher();
        let request = fetcher.file_request(
            true,
            &tenant(),
            None,
            "http://provider.example/f.ndjson?sig=secret",
            &[],
            false,
            &[],
        );
        let wire = futures::stream::unfold(0usize, move |sent| async move {
            if sent == chunks {
                return None;
            }
            if !every.is_zero() {
                tokio::time::sleep(every).await;
            }
            Some((
                Ok::<Bytes, reqwest::Error>(Bytes::from(vec![b'a'; chunk_len])),
                sent + 1,
            ))
        });
        ResumableBody {
            request,
            body: Some(Box::pin(wire)),
            encoding: BodyEncoding::Identity,
            delivered: 0,
            skip: 0,
            validator: None,
            complete_length: None,
            body_end: None,
            retries: 0,
            progress_mark: 0,
            policy: RetryPolicy::default(),
            meter: RateMeter::new(floor),
        }
    }

    /// One line every 2 s never trips the idle read timeout and never fails,
    /// so only the rate floor ends it: at the end of the first window, with
    /// an error naming both settings, and without a resume (#2773).
    #[tokio::test(start_paused = true)]
    async fn test_a_dripping_stream_fails_at_the_end_of_its_first_window() {
        let mut body = paced_body(1_000_000, 100, Duration::from_secs(2), SLOW_FLOOR);
        let started = tokio::time::Instant::now();
        let mut chunks = 0usize;
        let err = loop {
            match body.next_chunk().await {
                Ok(Some(_)) => chunks += 1,
                Ok(None) => panic!("a dripping body does not end cleanly"),
                Err(e) => break e.to_string(),
            }
        };
        assert_eq!(chunks, 29);
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_secs(60) && elapsed < Duration::from_secs(61),
            "{elapsed:?}"
        );
        assert!(
            err.contains("HFS_BULK_SUBMIT_MIN_STREAM_BYTES_PER_SEC"),
            "{err}"
        );
        assert!(err.contains("HFS_BULK_SUBMIT_MIN_STREAM_WINDOW"), "{err}");
        assert!(err.contains("http://provider.example/f.ndjson"), "{err}");
        assert!(!err.contains("secret"), "{err}");
        assert_eq!(body.retries, 0, "a slow file is not resumed");
        assert!(matches!(body.next_chunk().await, Ok(None)));
    }

    /// The same origin read by an ingest that takes far longer than a window
    /// between reads: the time the reader spends elsewhere is not the
    /// origin's, so the file completes.
    #[tokio::test(start_paused = true)]
    async fn test_a_slow_reader_does_not_fail_a_fast_origin() {
        let mut body = paced_body(20, 100, Duration::ZERO, SLOW_FLOOR);
        let started = tokio::time::Instant::now();
        let mut delivered = 0usize;
        while let Some(chunk) = body.next_chunk().await.expect("the origin is not slow") {
            delivered += chunk.len();
            tokio::time::sleep(Duration::from_secs(300)).await;
        }
        assert_eq!(delivered, 2000);
        assert!(started.elapsed() >= Duration::from_secs(6000));
    }

    /// Hours of a body arriving above the floor are left alone.
    #[tokio::test(start_paused = true)]
    async fn test_a_long_stream_above_the_floor_completes() {
        let mut body = paced_body(7200, 2048, Duration::from_secs(1), SLOW_FLOOR);
        let mut delivered = 0usize;
        while let Some(chunk) = body.next_chunk().await.expect("the body is fast enough") {
            delivered += chunk.len();
        }
        assert_eq!(delivered, 7200 * 2048);
    }

    #[tokio::test(start_paused = true)]
    async fn test_a_dripping_stream_completes_when_the_floor_is_off() {
        let off = MinStreamRate {
            bytes_per_sec: 0,
            window: Duration::from_secs(60),
        };
        let mut body = paced_body(500, 1, Duration::from_secs(30), off);
        let mut delivered = 0usize;
        while let Some(chunk) = body.next_chunk().await.expect("no floor is set") {
            delivered += chunk.len();
        }
        assert_eq!(delivered, 500);
    }

    /// Through `open_file_stream`, against a socket: the configured floor
    /// reaches the body, the read fails naming the setting, and the file is
    /// requested once.
    #[tokio::test]
    async fn test_a_dripping_file_fails_through_open_file_stream_and_is_not_requested_again() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let accepted = Arc::clone(&connections);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                accepted.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut request = [0u8; 4096];
                    let _ = socket.read(&mut request).await;
                    let _ = socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 50000000\r\n\r\n")
                        .await;
                    let line = b"{\"resourceType\":\"Patient\",\"id\":\"p\"}\n";
                    while socket.write_all(line).await.is_ok() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                });
            }
        });

        let fetcher = quick_fetcher().with_min_stream_rate(1_000_000, Duration::from_millis(100));
        let (read, len) = read_file(&fetcher, &format!("http://{addr}/f.ndjson"), None).await;
        assert_eq!(len, Some(50_000_000));
        let err = read.expect_err("a dripping file fails").to_string();
        assert!(
            err.contains("HFS_BULK_SUBMIT_MIN_STREAM_BYTES_PER_SEC"),
            "{err}"
        );
        assert_eq!(connections.load(Ordering::SeqCst), 1, "{err}");
    }

    #[test]
    fn test_retry_delays_double() {
        let policy = RetryPolicy::default();
        assert_eq!(policy.delay(1), Duration::from_secs(1));
        assert_eq!(policy.delay(2), Duration::from_secs(2));
        assert_eq!(policy.delay(3), Duration::from_secs(4));
    }

    #[test]
    fn test_if_range_prefers_a_strong_etag_and_skips_weak_ones() {
        let mut headers = HeaderMap::new();
        headers.insert(header::ETAG, "W/\"weak\"".parse().unwrap());
        headers.insert(
            header::LAST_MODIFIED,
            "Tue, 15 Sep 2026 10:00:00 GMT".parse().unwrap(),
        );
        assert_eq!(
            if_range_validator(&headers),
            Some((
                header::LAST_MODIFIED,
                "Tue, 15 Sep 2026 10:00:00 GMT".to_string()
            ))
        );
        headers.insert(header::ETAG, "\"strong\"".parse().unwrap());
        assert_eq!(
            if_range_validator(&headers),
            Some((header::ETAG, "\"strong\"".to_string()))
        );
    }

    #[test]
    fn test_parse_content_range() {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_RANGE, "bytes 100-199/200".parse().unwrap());
        assert_eq!(parse_content_range(&headers), Some((100, 199, Some(200))));
        headers.insert(header::CONTENT_RANGE, "bytes 5-9/*".parse().unwrap());
        assert_eq!(parse_content_range(&headers), Some((5, 9, None)));
        // Inverted, or past the complete length: not usable.
        headers.insert(header::CONTENT_RANGE, "bytes 9-5/*".parse().unwrap());
        assert_eq!(parse_content_range(&headers), None);
        headers.insert(header::CONTENT_RANGE, "bytes 0-200/200".parse().unwrap());
        assert_eq!(parse_content_range(&headers), None);
        headers.insert(header::CONTENT_RANGE, "bytes */200".parse().unwrap());
        assert_eq!(parse_content_range(&headers), None);
        assert_eq!(parse_unsatisfied_range(&headers), Some(200));
    }

    #[tokio::test]
    async fn test_decrypts_file_with_flattened_key_value() {
        let key = [7u8; 32];
        let plaintext = b"{\"resourceType\":\"Patient\",\"id\":\"x\"}\n";
        let compact = seal(&key, plaintext);
        let enc_key = json!({"coding": {"code": "jwe"}, "value": B64URL.encode(key)});

        let f = fetcher();
        let keys = f.resolve_keys(Some(&enc_key)).unwrap();
        let out = f
            .decrypt_file(compact.clone().into_bytes(), keys.as_ref())
            .await
            .unwrap();
        assert_eq!(out, plaintext);

        // A wrong key fails the authentication tag.
        let wrong = json!({"value": B64URL.encode([9u8; 32])});
        let wrong_keys = f.resolve_keys(Some(&wrong)).unwrap();
        assert!(
            f.decrypt_file(compact.into_bytes(), wrong_keys.as_ref())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_decrypts_file_with_spec_shaped_parts() {
        // The spec shape: fileEncryptionKey is a part with `coding`/`value` parts.
        let key = [11u8; 32];
        let plaintext = b"line\n";
        let compact = seal(&key, plaintext);
        let enc_key = json!({
            "name": "fileEncryptionKey",
            "part": [
                {"name": "coding", "valueCoding": {
                    "system": "http://hl7.org/fhir/uv/bulkdata/ValueSet/file-encryption-type",
                    "code": "jwe"
                }},
                {"name": "value", "valueString": B64URL.encode(key)},
            ]
        });
        let f = fetcher();
        let keys = f.resolve_keys(Some(&enc_key)).unwrap();
        let out = f
            .decrypt_file(compact.into_bytes(), keys.as_ref())
            .await
            .unwrap();
        assert_eq!(out, plaintext);
    }

    #[tokio::test]
    async fn test_accepts_an_oct_jwk_as_the_key_value() {
        let key = [13u8; 32];
        let plaintext = b"jwk\n";
        let compact = seal(&key, plaintext);
        let jwk = json!({"kty": "oct", "k": B64URL.encode(key)}).to_string();
        let enc_key = json!({"value": jwk});
        let f = fetcher();
        let keys = f.resolve_keys(Some(&enc_key)).unwrap();
        let out = f
            .decrypt_file(compact.into_bytes(), keys.as_ref())
            .await
            .unwrap();
        assert_eq!(out, plaintext);
    }

    #[tokio::test]
    async fn test_unwraps_a_jwe_wrapped_content_encryption_key() {
        use p256::elliptic_curve::Generate;

        // The provider delivers the CEK as an ECDH-ES JWE addressed to HFS's
        // public key, rather than putting the raw key in `value`.
        let recipient = p256::SecretKey::generate();
        let ephemeral = p256::SecretKey::generate();
        let epk = crate::jwe::test_jwk::p256_public(&ephemeral.public_key());
        let z = p256::ecdh::diffie_hellman(
            ephemeral.to_nonzero_scalar(),
            recipient.public_key().as_affine(),
        );
        let wrap_cek = crate::jwe::concat_kdf(z.raw_secret_bytes(), "A256GCM", b"", b"", 32);

        let cek = [17u8; 32];
        let iv = [23u8; 12];
        let header =
            serde_json::json!({"alg": "ECDH-ES", "enc": "A256GCM", "epk": epk}).to_string();
        let header_b64 = B64URL.encode(&header);
        let sealed = Aes256Gcm::new_from_slice(&wrap_cek)
            .unwrap()
            .encrypt(
                Nonce::<U12>::from_slice(&iv),
                Payload {
                    // The wrapped payload is the file CEK, base64url-encoded.
                    msg: B64URL.encode(cek).as_bytes(),
                    aad: header_b64.as_bytes(),
                },
            )
            .unwrap();
        let (ct, tag) = sealed.split_at(sealed.len() - 16);
        let key_jwe = format!(
            "{}..{}.{}.{}",
            header_b64,
            B64URL.encode(iv),
            B64URL.encode(ct),
            B64URL.encode(tag)
        );

        let plaintext = b"wrapped\n";
        let file = seal(&cek, plaintext);
        let enc_key = json!({"value": key_jwe});

        let f = fetcher().with_decryption_keys(vec![PrivateKey::P256 {
            kid: None,
            key: recipient,
        }]);
        let keys = f.resolve_keys_off_runtime(Some(&enc_key)).await.unwrap();
        let out = f
            .decrypt_file(file.into_bytes(), keys.as_ref())
            .await
            .unwrap();
        assert_eq!(out, plaintext);

        // Without the private key the failure names the missing configuration.
        let err = fetcher().resolve_keys(Some(&enc_key)).unwrap_err();
        assert!(
            err.to_string().contains("HFS_BULK_SUBMIT_DECRYPTION_KEY"),
            "{err}"
        );
    }

    #[test]
    fn test_rejects_unknown_encryption_coding() {
        let enc_key = json!({"coding": {"code": "pgp"}, "value": "AAAA"});
        let err = fetcher().resolve_keys(Some(&enc_key)).unwrap_err();
        assert!(err.to_string().contains("'pgp'"), "{err}");
    }

    #[test]
    fn test_rejects_missing_key_value() {
        let enc_key = json!({"coding": {"code": "jwe"}});
        let err = fetcher().resolve_keys(Some(&enc_key)).unwrap_err();
        assert!(err.to_string().contains("value is required"), "{err}");
    }

    #[test]
    fn test_rejects_unusable_key_value() {
        let enc_key = json!({"value": "not-a-key"});
        let err = fetcher().resolve_keys(Some(&enc_key)).unwrap_err();
        assert!(err.to_string().contains("base64url"), "{err}");
    }

    #[tokio::test]
    async fn test_rejects_a_plaintext_file_when_a_key_was_supplied() {
        let enc_key = json!({"value": B64URL.encode([5u8; 32])});
        let f = fetcher();
        let keys = f.resolve_keys(Some(&enc_key)).unwrap();
        let err = f
            .decrypt_file(b"{\"resourceType\":\"Patient\"}\n".to_vec(), keys.as_ref())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("is not a JWE"), "{err}");
    }

    #[test]
    fn test_interpret_cek_forms() {
        // base64url of a 32-byte key
        assert_eq!(
            interpret_cek(B64URL.encode([1u8; 32]).as_bytes())
                .unwrap()
                .len(),
            32
        );
        // oct JWK
        let jwk = json!({"kty": "oct", "k": B64URL.encode([2u8; 16])}).to_string();
        assert_eq!(interpret_cek(jwk.as_bytes()).unwrap().len(), 16);
        // raw bytes at a valid AES length
        assert_eq!(interpret_cek(&[3u8; 64]).unwrap().len(), 64);
        // nothing usable
        assert!(interpret_cek(b"nope").is_none());
        assert!(interpret_cek(&[4u8; 17]).is_none());
    }

    #[test]
    fn test_memory_budget_counts_in_whole_units_and_releases_on_drop() {
        assert_eq!(MemoryBudget::units(0), 0);
        assert_eq!(MemoryBudget::units(1), 1);
        assert_eq!(MemoryBudget::units(MEMORY_BUDGET_UNIT_BYTES), 1);
        assert_eq!(MemoryBudget::units(MEMORY_BUDGET_UNIT_BYTES + 1), 2);
        assert_eq!(MemoryBudget::units(u64::MAX), u32::MAX);

        let budget = MemoryBudget::new(10 * MEMORY_BUDGET_UNIT_BYTES);
        assert_eq!(budget.total, 10);
        let mut held = budget.try_reserve(6).expect("six of ten are free");
        assert_eq!(budget.semaphore.available_permits(), 4);
        assert!(budget.try_reserve(5).is_none());

        assert!(held.try_grow(4), "a smaller share is already covered");
        assert_eq!(budget.semaphore.available_permits(), 4);
        assert!(held.try_grow(10));
        assert_eq!(budget.semaphore.available_permits(), 0);
        assert!(!held.try_grow(11));
        assert_eq!(budget.semaphore.available_permits(), 0);

        held.shrink_to(3);
        assert_eq!(budget.semaphore.available_permits(), 7);
        drop(held);
        assert_eq!(budget.semaphore.available_permits(), 10);
    }

    #[test]
    fn test_hold_releases_a_share_it_cannot_grow() {
        let f = fetcher().with_encrypted_memory_budget(10 * MEMORY_BUDGET_UNIT_BYTES);
        let other = f.memory_budget.try_reserve(5).unwrap();
        let mut reservation = None;

        let waits = f
            .hold(&mut reservation, 4 * MEMORY_BUDGET_UNIT_BYTES, "u")
            .unwrap();
        assert_eq!(waits, None);
        assert_eq!(f.memory_budget.semaphore.available_permits(), 1);

        let waits = f
            .hold(&mut reservation, 8 * MEMORY_BUDGET_UNIT_BYTES, "u")
            .unwrap();
        assert_eq!(waits, Some(8));
        assert!(reservation.is_none(), "nothing is held while waiting");
        assert_eq!(f.memory_budget.semaphore.available_permits(), 5);

        let err = f
            .hold(&mut reservation, 11 * MEMORY_BUDGET_UNIT_BYTES, "u")
            .unwrap_err()
            .to_string();
        drop(other);
        assert_eq!(f.memory_budget.semaphore.available_permits(), 10);
        // Without trusted providers the detail stays in the log.
        assert!(err.contains("the reason is in the server log"), "{err}");
    }

    #[test]
    fn test_the_default_budget_follows_the_file_ceiling_until_one_is_set() {
        let f = fetcher().with_body_limits(DEFAULT_MAX_MANIFEST_BYTES, MEMORY_BUDGET_UNIT_BYTES);
        assert_eq!(f.memory_budget.total, ENCRYPTED_FILE_MEMORY_MULTIPLE as u32);
        assert_eq!(f.encrypted_file_charge(None), 4 * MEMORY_BUDGET_UNIT_BYTES);
        assert_eq!(f.encrypted_file_charge(Some(10)), 40);
        assert_eq!(
            f.encrypted_file_charge(Some(u64::MAX)),
            4 * MEMORY_BUDGET_UNIT_BYTES
        );

        let f = fetcher()
            .with_encrypted_memory_budget(7 * MEMORY_BUDGET_UNIT_BYTES)
            .with_body_limits(DEFAULT_MAX_MANIFEST_BYTES, MEMORY_BUDGET_UNIT_BYTES);
        assert_eq!(f.memory_budget.total, 7);
    }

    #[test]
    fn test_a_body_of_undeclared_length_is_covered_a_step_at_a_time() {
        let step = ENCRYPTED_FILE_GROWTH_STEP_BYTES;
        let f = fetcher().with_body_limits(DEFAULT_MAX_MANIFEST_BYTES, 10 * step + 1);
        assert_eq!(f.covered_after(0), step);
        assert_eq!(f.covered_after(1), step);
        assert_eq!(f.covered_after(step), step);
        assert_eq!(f.covered_after(step + 1), 2 * step);
        assert_eq!(f.covered_after(10 * step + 1), 10 * step + 1);
        assert_eq!(f.ceiling_units(), f.memory_budget.total);

        let small = fetcher().with_body_limits(DEFAULT_MAX_MANIFEST_BYTES, 100);
        assert_eq!(small.covered_after(0), 100);

        let tight = fetcher()
            .with_encrypted_memory_budget(7 * MEMORY_BUDGET_UNIT_BYTES)
            .with_body_limits(DEFAULT_MAX_MANIFEST_BYTES, 10 * step);
        assert_eq!(tight.ceiling_units(), 7);
    }

    /// The scenario of #3541: a body of undeclared length that arrives
    /// slowly holds the charge of what it has received, so another encrypted
    /// file is read meanwhile.
    #[tokio::test]
    async fn test_a_slow_body_of_undeclared_length_does_not_hold_the_budget() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let slow_addr = listener.local_addr().unwrap();
        let (release, held_open) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request).await;
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\neyJ\r\n")
                .await;
            let _ = socket.flush().await;
            let _ = held_open.await;
        });

        let key = [7u8; 32];
        let plaintext = ndjson_patients(200);
        let compact = seal(&key, &plaintext).into_bytes();
        let enc_key = json!({"coding": {"code": "jwe"}, "value": B64URL.encode(key)});
        let (base, _requests) = scripted_server(vec![Scripted::ok(&compact)]).await;

        let f = Arc::new(quick_fetcher().with_body_limits(DEFAULT_MAX_MANIFEST_BYTES, 1024 * 1024));
        let total = f.memory_budget.total as usize;
        let step =
            MemoryBudget::units(ENCRYPTED_FILE_GROWTH_STEP_BYTES * ENCRYPTED_FILE_MEMORY_MULTIPLE)
                as usize;

        let slow = {
            let f = Arc::clone(&f);
            let enc_key = enc_key.clone();
            tokio::spawn(async move {
                f.open_file_stream(
                    &tenant(),
                    None,
                    &format!("http://{slow_addr}/slow.ndjson.jwe"),
                    &[],
                    false,
                    &[],
                    Some(&enc_key),
                )
                .await
                .is_ok()
            })
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            while f.memory_budget.semaphore.available_permits() == total {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the slow file is charged once its response arrives");
        assert_eq!(
            f.memory_budget.semaphore.available_permits(),
            total - step,
            "a body of undeclared length holds one step, not the file ceiling"
        );

        let (read, _) = read_file(&f, &format!("{base}/small.ndjson.jwe"), Some(&enc_key)).await;
        assert_eq!(read.unwrap(), plaintext);
        assert!(!slow.is_finished(), "the slow file is still downloading");

        slow.abort();
        drop(release);
    }

    /// A step that is not free gives back what the file held and drops what
    /// it had read; the file waits for the charge of a file at the ceiling
    /// and is requested again.
    #[tokio::test]
    async fn test_a_growth_step_that_is_not_free_gives_the_share_back_and_refetches() {
        let key = [7u8; 32];
        let plaintext = ndjson_patients(4000);
        let compact = seal(&key, &plaintext).into_bytes();
        assert!(compact.len() as u64 > 2 * ENCRYPTED_FILE_GROWTH_STEP_BYTES);
        let enc_key = json!({"coding": {"code": "jwe"}, "value": B64URL.encode(key)});
        let (base, requests) = scripted_server(vec![
            Scripted::ok(&compact).header("Transfer-Encoding: chunked"),
        ])
        .await;

        let f = quick_fetcher_at(&base).with_body_limits(DEFAULT_MAX_MANIFEST_BYTES, 1024 * 1024);
        let total = f.memory_budget.total;
        let first_step =
            MemoryBudget::units(ENCRYPTED_FILE_GROWTH_STEP_BYTES * ENCRYPTED_FILE_MEMORY_MULTIPLE);
        let other = f
            .memory_budget
            .try_reserve(total - first_step - 1)
            .expect("the budget is free");
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(other);
        });

        let (read, _) = read_file(&f, &format!("{base}/f.ndjson.jwe"), Some(&enc_key)).await;
        assert_eq!(read.unwrap(), plaintext);
        assert_eq!(
            requests.lock().unwrap().len(),
            2,
            "the file is requested again once it holds the charge of a file at the ceiling"
        );
        assert_eq!(
            f.memory_budget.semaphore.available_permits(),
            total as usize,
            "everything is released once the reader is dropped"
        );
    }

    #[tokio::test]
    async fn test_a_file_that_gets_no_memory_in_time_fails_naming_the_setting() {
        let key = [7u8; 32];
        let compact = seal(&key, &ndjson_patients(200)).into_bytes();
        let enc_key = json!({"coding": {"code": "jwe"}, "value": B64URL.encode(key)});
        let (base, requests) = scripted_server(vec![Scripted::ok(&compact)]).await;

        let f = quick_fetcher()
            .with_body_limits(DEFAULT_MAX_MANIFEST_BYTES, 1024 * 1024)
            .with_encrypted_memory_wait_timeout(Duration::from_millis(200));
        let total = f.memory_budget.total;
        let other = f
            .memory_budget
            .try_reserve(total)
            .expect("the budget is free");

        let started = std::time::Instant::now();
        let err = match f
            .open_file_stream(
                &tenant(),
                None,
                &format!("{base}/f.ndjson.jwe"),
                &[],
                false,
                &[],
                Some(&enc_key),
            )
            .await
        {
            Err(e) => e.to_string(),
            Ok(_) => panic!("a file that never gets its charge opens no stream"),
        };
        assert!(
            err.contains("HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_WAIT_TIMEOUT"),
            "{err}"
        );
        assert!(
            err.contains("HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_BUDGET_BYTES"),
            "{err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the wait ended at its deadline"
        );
        assert_eq!(
            requests.lock().unwrap().len(),
            1,
            "a file that gave up waiting is not requested again"
        );
        assert_eq!(
            f.memory_budget.semaphore.available_permits(),
            0,
            "a wait that timed out keeps no permits"
        );
        drop(other);
        assert_eq!(
            f.memory_budget.semaphore.available_permits(),
            total as usize
        );
    }

    /// #3796: the time a file waited for the memory budget is reported apart
    /// from the open, whether the open then fails or succeeds, and a file
    /// that did not wait reports none.
    #[tokio::test]
    async fn test_the_wait_for_memory_is_reported_apart_from_the_fetch() {
        let key = [7u8; 32];
        let plaintext = ndjson_patients(200);
        let compact = seal(&key, &plaintext).into_bytes();
        let enc_key = json!({"coding": {"code": "jwe"}, "value": B64URL.encode(key)});
        let (base, _requests) = scripted_server(vec![
            Scripted::ok(&compact),
            Scripted::ok(&compact),
            Scripted::ok(&compact),
            Scripted::ok(&compact),
        ])
        .await;
        let url = format!("{base}/f.ndjson.jwe");

        let f = quick_fetcher()
            .with_body_limits(DEFAULT_MAX_MANIFEST_BYTES, 1024 * 1024)
            .with_encrypted_memory_wait_timeout(Duration::from_millis(400));
        let total = f.memory_budget.total;

        let (opened, waited) = f
            .open_file_stream_timed(&tenant(), None, &url, &[], false, &[], Some(&enc_key))
            .await;
        assert!(opened.is_ok(), "the budget is free");
        assert_eq!(waited, Duration::ZERO, "a file that did not wait");
        drop(opened);

        let other = f
            .memory_budget
            .try_reserve(total)
            .expect("the budget is free");
        let (opened, waited) = f
            .open_file_stream_timed(&tenant(), None, &url, &[], false, &[], Some(&enc_key))
            .await;
        match opened {
            Err(e) => assert!(
                e.to_string()
                    .contains("HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_WAIT_TIMEOUT"),
                "{e}"
            ),
            Ok(_) => panic!("a file that never gets its charge opens no stream"),
        }
        assert!(
            waited >= Duration::from_millis(350),
            "a wait that timed out is reported whole: {waited:?}"
        );

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            drop(other);
        });
        let (opened, waited) = f
            .open_file_stream_timed(&tenant(), None, &url, &[], false, &[], Some(&enc_key))
            .await;
        assert!(opened.is_ok(), "the file opens once the memory is released");
        assert!(
            waited >= Duration::from_millis(100) && waited < Duration::from_millis(400),
            "the wait before a successful open is reported: {waited:?}"
        );
    }
}

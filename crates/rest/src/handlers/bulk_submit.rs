//! FHIR Bulk Data Submit (`$bulk-submit`) handlers.
//!
//! HFS is the **Data Consumer**: `POST /$bulk-submit` records a submission and
//! enqueues its manifest for asynchronous fetch + ingest; `POST /$bulk-submit-status`
//! returns a `Content-Location` the provider polls; `GET`/`DELETE` on that location
//! poll / cancel; and `GET /bulk-submit-file/{token}/{part}` serves HFS-hosted
//! status-manifest artifacts.
//!
//! Implements the FHIR Bulk Data Access **Submit** operation:
//! <https://build.fhir.org/ig/HL7/bulk-data/en/submit.html>.

use std::collections::HashSet;
use std::time::Duration;

use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, StatusCode},
    response::Response,
};
use helios_auth::Principal;
use helios_auth::scope::SmartPermissions;
use helios_persistence::TenantContext;
use helios_persistence::core::bulk_submit_input::redact_url;
use helios_persistence::core::{
    DownloadUrl, ExportPartKey, IMPORT_MODE_PARAMETER_URL, ImportMode, ManifestFetchParams,
    ManifestPhase, ManifestStatus, ResourceStorage, SubmissionId, SubmissionStatus, SubmitFileRow,
    submission_output_job_id, submit_artifact_key,
};
use serde_json::{Value, json};

use super::bulk_common::{first_value, parse_query_pairs};
use crate::bulk_submit_oauth::{ProviderClients, ProviderTenants, TrustedProviders};
use crate::bulk_submit_submitters::SubmitterClients;
use crate::config::BulkSubmitConfig;
use crate::error::{RestError, RestResult};
use crate::extractors::{PeerIp, RateLimitPeer, TenantExtractor};
use crate::rate_limit::{RateKeys, RateLimiter};
use crate::state::AppState;

/// The SMART operation scope authorizing every `$bulk-submit` surface.
const SUBMIT_SCOPE: &str = "bulk-submit";

/// Query parameter selecting a status-manifest page (1-based).
const PAGE_PARAM: &str = "page";

/// Groups a count into thousands (`609191` → `"609,191"`) for the
/// operator-facing progress line (#954).
fn group_thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn external_download_url(download: &DownloadUrl) -> Option<String> {
    (!download.requires_access_token).then(|| download.url.clone())
}

fn advertised_download_url(download: &DownloadUrl, fallback: impl FnOnce() -> String) -> String {
    external_download_url(download).unwrap_or_else(fallback)
}

/// The code system for the `submissionStatus` Coding (per the IG).
const SUBMISSION_STATUS_SYSTEM: &str = "http://hl7.org/fhir/event-status";
/// The pre-STU4 draft's status system, still sent by providers tracking the
/// older spec (the SMART reference provider among them). Accepted leniently;
/// its `complete`/`aborted` codes map onto `completed`/`stopped`.
const LEGACY_SUBMISSION_STATUS_SYSTEM: &str =
    "http://hl7.org/fhir/uv/bulkdata/ValueSet/submission-status";

fn not_implemented() -> RestError {
    RestError::NotImplemented {
        feature: "Bulk Data Submit is disabled or unsupported by this backend".to_string(),
    }
}

fn bad_request(msg: impl Into<String>) -> RestError {
    RestError::BadRequest {
        message: msg.into(),
    }
}

/// One artifact resolved to the exact output-store key and REST route part.
#[derive(Debug)]
struct ResolvedSubmitArtifact<'a> {
    key: ExportPartKey,
    route_part: String,
    row: &'a SubmitFileRow,
}

/// Reconstructs a legacy artifact's resource-part route and key.
///
/// Only `SubmitFileRow::legacy_locator == true` authorizes this fallback. The
/// flag itself, rather than the shape of `file_path`, is the compatibility
/// decision, so a malformed new row can never be silently treated as legacy.
fn legacy_submit_artifact_route_part(row: &SubmitFileRow) -> String {
    let resource_type = row
        .resource_type
        .clone()
        .unwrap_or_else(|| "OperationOutcome".into());
    format!("{resource_type}-{}", row.part_index)
}

/// Resolves one recorded artifact to its exact key and route.
///
/// New rows must carry an owning manifest ID and their exact v1 locator.
/// Legacy rows use the pre-manifest resource-part route only because their
/// explicit flag says so. Callers that expose the whole set must first reject
/// duplicate route parts.
fn resolve_submit_artifacts<'a>(
    tenant: &TenantContext,
    submission_id: &SubmissionId,
    files: &'a [SubmitFileRow],
) -> RestResult<Vec<ResolvedSubmitArtifact<'a>>> {
    files
        .iter()
        .map(|row| {
            if row.legacy_locator {
                let resource_type = row
                    .resource_type
                    .clone()
                    .unwrap_or_else(|| "OperationOutcome".into());
                let route_part = legacy_submit_artifact_route_part(row);
                let key = ExportPartKey {
                    tenant_id: tenant.tenant_id().as_str().to_string(),
                    job_id: submission_output_job_id(submission_id),
                    resource_type,
                    file_type: row.file_type.clone(),
                    part_index: row.part_index,
                    fencing_token: row.fencing_token,
                };
                return Ok(ResolvedSubmitArtifact {
                    key,
                    route_part,
                    row,
                });
            }

            let manifest_id =
                row.manifest_id
                    .as_deref()
                    .ok_or_else(|| RestError::InternalError {
                        message: format!(
                            "manifest-aware bulk-submit artifact is missing manifest_id: {}",
                            row.file_path
                        ),
                    })?;
            let key = submit_artifact_key(
                tenant,
                submission_id,
                manifest_id,
                &row.file_type,
                row.resource_type.as_deref(),
                row.part_index,
                row.fencing_token,
            );
            if row.file_path != key.resource_type {
                return Err(RestError::InternalError {
                    message: format!(
                        "stored submit artifact locator does not match its manifest identity: {}",
                        row.file_path
                    ),
                });
            }
            Ok(ResolvedSubmitArtifact {
                route_part: key.resource_type.clone(),
                key,
                row,
            })
        })
        .collect()
}

/// Resolves the complete visible artifact set and rejects ambiguous routes.
///
/// A legacy collision across `file_type` or manifest generations yields the
/// same REST route for two artifacts. Rejecting before slicing keeps every
/// page deterministic and prevents a valid-looking route from silently
/// selecting the first collision.
fn resolve_visible_submit_artifacts<'a>(
    tenant: &TenantContext,
    submission_id: &SubmissionId,
    files: &'a [SubmitFileRow],
) -> RestResult<Vec<ResolvedSubmitArtifact<'a>>> {
    let resolved_files = resolve_submit_artifacts(tenant, submission_id, files)?;
    let mut route_parts = HashSet::with_capacity(resolved_files.len());
    for artifact in &resolved_files {
        if !route_parts.insert(artifact.route_part.as_str()) {
            return Err(RestError::InternalError {
                message: format!(
                    "ambiguous bulk-submit artifact route: {}",
                    artifact.route_part
                ),
            });
        }
    }
    Ok(resolved_files)
}

/// Enforces the `system/bulk-submit` operation scope, or a system wildcard
/// that carries the create bit, when auth is enabled.
fn check_submit_scope(principal: Option<&Principal>) -> RestResult<()> {
    if let Some(p) = principal {
        if !p
            .scopes
            .grants_operation(SUBMIT_SCOPE, SmartPermissions::CREATE)
        {
            return Err(RestError::Forbidden {
                message:
                    "the `system/bulk-submit` scope (or a `system/*` scope with `c`) is required"
                        .to_string(),
            });
        }
    }
    Ok(())
}

/// Ownership check for the status / cancel / file surfaces and for a kick-off
/// that names an existing submission: the principal must own the submission
/// (subject match) or hold a system wildcard scope carrying the bit the surface
/// implies (`r` to look, `c` to continue, `d` to cancel or stop).
/// Auth-disabled → allowed.
fn owns_submission(
    principal: Option<&Principal>,
    owner_subject: Option<&str>,
    wildcard_permission: SmartPermissions,
) -> bool {
    match principal {
        None => true,
        Some(p) => {
            owner_subject == Some(p.subject.as_str())
                || p.scopes.has_system_scope(wildcard_permission)
        }
    }
}

/// The recorded owner of an existing submission. The job store keeps it on the
/// submission row and exposes it on the poll-token target only, so the token
/// is ensured (minted once, then reused) and resolved.
async fn submission_owner(
    jobs: &std::sync::Arc<dyn helios_persistence::core::BulkSubmitJobStore>,
    ctx: &TenantContext,
    sub_id: &SubmissionId,
) -> RestResult<Option<String>> {
    let token = jobs
        .ensure_poll_token(ctx, sub_id)
        .await
        .map_err(RestError::from)?;
    Ok(jobs
        .resolve_poll_token(&token)
        .await
        .map_err(RestError::from)?
        .and_then(|target| target.owner_subject))
}

/// The `404` for a submission the principal does not own: the surface does not
/// confirm that another client's submission exists.
fn not_owned(sub_id: &SubmissionId) -> RestError {
    RestError::NotFound {
        resource_type: "Submission".to_string(),
        id: sub_id.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Status-poll rate limiting
// ---------------------------------------------------------------------------

/// Most buckets one status-poll limiter holds. A bucket is a few hundred bytes
/// at the default limit, so a full map stays in the tens of megabytes; past it
/// a new client or token is refused for a window rather than added.
const POLL_LIMITER_MAX_KEYS: usize = 100_000;

/// Buckets for the status-poll surface. Private to this module, so a hammering
/// poller cannot spend another surface's budget. A poll that ends in a billed
/// miss is taken back out of its bucket (see [`poll_miss`]), so the map holds
/// the tokens that resolved for a client and its size follows real submissions.
static POLL_LIMITER: RateLimiter = RateLimiter::with_max_keys(POLL_LIMITER_MAX_KEYS);

/// One bucket per client (principal, else peer address), charged for each poll
/// that answers `404`: a token that resolves to nothing, or to a submission the
/// client may not see. The per-token limit cannot stop a client that invents a
/// new token per request, since each one starts a fresh bucket; this one is
/// shared by all of a client's tokens and is checked before the lookup, so once
/// it is spent the made-up tokens cost a `429` and no job-store work. Polls of
/// a client's own submissions never charge it.
///
/// The cancel and file routes take the same token and spend the same budget:
/// a token costs a client the same whichever route it is sent to.
static POLL_MISS_LIMITER: RateLimiter = RateLimiter::with_max_keys(POLL_LIMITER_MAX_KEYS);

/// The client a poll miss is billed to: the principal, else the peer address
/// (an IPv6 one together with the wider network around it).
/// `None` with neither: there is no client to tell apart, and one bucket for
/// every anonymous caller would let a few misses throttle all of them.
fn poll_client_key(principal: Option<&Principal>, peer: Option<RateLimitPeer>) -> Option<RateKeys> {
    match principal {
        Some(p) => Some(RateKeys::single(format!("sub:{}", p.subject))),
        None => peer.map(|peer| peer.rate_keys("")),
    }
}

fn poll_miss_rejection(cfg: &BulkSubmitConfig, retry_after_secs: u64) -> RestError {
    RestError::TooManyRequests {
        message: format!(
            "too many requests for unknown submissions (max {} per {}s); honour the \
             Retry-After header",
            cfg.poll_rate_limit, cfg.poll_rate_window_secs
        ),
        retry_after_secs: Some(retry_after_secs),
    }
}

/// Refuses a poll, cancel or file request from a client that has spent its
/// budget of `404`s, before any per-token bucket or lookup. Spends nothing.
fn check_poll_miss_ceiling(
    cfg: &BulkSubmitConfig,
    principal: Option<&Principal>,
    peer: Option<RateLimitPeer>,
) -> RestResult<()> {
    let Some(client) = poll_client_key(principal, peer) else {
        return Ok(());
    };
    if cfg.poll_rate_limit == 0 {
        return Ok(());
    }
    POLL_MISS_LIMITER
        .peek_window(
            &client,
            cfg.poll_rate_limit,
            Duration::from_secs(cfg.poll_rate_window_secs),
        )
        .map_err(|limited| poll_miss_rejection(cfg, limited.retry_after_secs))
}

/// Charges one miss to the client's budget. `true` when it was recorded;
/// `false` when the limiter is off, the caller has no client identity, or the
/// miss limiter refused the charge.
fn charge_token_miss(
    cfg: &BulkSubmitConfig,
    principal: Option<&Principal>,
    peer: Option<RateLimitPeer>,
) -> bool {
    cfg.poll_rate_limit > 0
        && poll_client_key(principal, peer).is_some_and(|client| {
            POLL_MISS_LIMITER
                .check_window(
                    &client,
                    cfg.poll_rate_limit,
                    Duration::from_secs(cfg.poll_rate_window_secs),
                )
                .is_ok()
        })
}

/// The `404` of a cancel or file request whose token names no submission the
/// client may act on, charged to the same miss budget as a poll that misses.
/// These routes open no per-token bucket, so there is none to give back.
fn token_miss(
    cfg: &BulkSubmitConfig,
    principal: Option<&Principal>,
    peer: Option<RateLimitPeer>,
    resource_type: &str,
    id: String,
) -> RestError {
    charge_token_miss(cfg, principal, peer);
    RestError::NotFound {
        resource_type: resource_type.to_string(),
        id,
    }
}

/// The `404` of a poll that found no submission the client may see, charged to
/// the client's miss budget.
///
/// Once the miss is charged, the poll is taken back out of its per-token
/// bucket, and a bucket it alone opened is dropped: the client's miss budget
/// already limits it, and invented tokens must not take up the room that polls
/// of real submissions need. Only this poll is given back: a token that also
/// resolved for the client under the same key (in its own tenant, say) keeps
/// the polls that were answered, so a miss never resets their count. The
/// wider network's bucket for the token gives back this poll only as well, so
/// a miss does not clear what the rest of that network spent on it. The poll
/// stays counted when the miss could not be charged (no client identity, or a
/// miss limiter with no room for this client), so such polls remain bounded
/// per token.
fn poll_miss(
    cfg: &BulkSubmitConfig,
    principal: Option<&Principal>,
    peer: Option<RateLimitPeer>,
    token: &str,
) -> RestError {
    if charge_token_miss(cfg, principal, peer) {
        POLL_LIMITER.refund(&poll_rate_limit_key(token, principal, peer));
    }
    RestError::NotFound {
        resource_type: "bulk-submit-status".to_string(),
        id: token.to_string(),
    }
}

/// Who a poll is billed to: the poll token scopes the bucket to one submission,
/// and the principal (else the peer address) separates clients sharing it. A
/// deployment with neither auth nor a recorded peer shares one bucket per
/// token — the restrictive reading, since polling is what we are limiting.
///
/// The token enters the key as its SHA-256, not verbatim: the limiter runs
/// before the token is resolved, so the segment is whatever the caller put in
/// the path, up to the URI limit, and it must not size the bucket.
fn poll_rate_limit_key(
    token: &str,
    principal: Option<&Principal>,
    peer: Option<RateLimitPeer>,
) -> RateKeys {
    use base64::Engine as _;
    use sha2::{Digest, Sha256};
    let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(token));
    match principal {
        Some(p) => RateKeys::single(format!("{token}|sub:{}", p.subject)),
        None => match peer {
            Some(peer) => peer.rate_keys(&format!("{token}|")),
            None => RateKeys::single(format!("{token}|anon")),
        },
    }
}

/// Enforces the per-client status-poll rate limit.
///
/// The Submit spec has Data Consumers rate-limit the status endpoint and tell a
/// throttled client when to come back, so the `429` carries the delta-seconds
/// until the window rolls forward (issue #399). `poll_rate_limit = 0` disables
/// the limiter outright.
fn check_poll_rate_limit(
    cfg: &BulkSubmitConfig,
    token: &str,
    principal: Option<&Principal>,
    peer: Option<RateLimitPeer>,
) -> RestResult<()> {
    if cfg.poll_rate_limit == 0 {
        return Ok(());
    }
    let key = poll_rate_limit_key(token, principal, peer);
    POLL_LIMITER
        .check_window(
            &key,
            cfg.poll_rate_limit,
            Duration::from_secs(cfg.poll_rate_window_secs),
        )
        .map_err(|limited| RestError::TooManyRequests {
            message: format!(
                "too many status polls (max {} per {}s); honour the Retry-After header",
                cfg.poll_rate_limit, cfg.poll_rate_window_secs
            ),
            retry_after_secs: Some(limited.retry_after_secs),
        })
}

/// Refuses a kick-off whose `manifestUrl` or `oauthMetadataUrl` is outside
/// the trusted Data Provider origins (`HFS_BULK_SUBMIT_TRUSTED_PROVIDERS`)
/// before anything is stored: the worker would refuse the fetch anyway, and
/// the submitter learns it now rather than from a failed manifest. An
/// `oauthMetadataUrl` must be at a provider origin: one the list names only
/// as a destination of another origin's tokens is refused too (#3632). With
/// no list configured every origin is accepted.
fn check_sources(req: &SubmitRequest, cfg: &BulkSubmitConfig) -> RestResult<()> {
    let trusted = TrustedProviders::parse(&cfg.trusted_providers)
        .unwrap_or_default()
        .allowing_private_networks(cfg.allow_private_networks);
    let named = req
        .manifest_url
        .iter()
        .map(|url| ("manifestUrl", url, trusted.refusal(url)))
        .chain(
            req.oauth_metadata_urls
                .iter()
                .map(|url| ("oauthMetadataUrl", url, trusted.provider_refusal(url))),
        );
    for (parameter, url, refusal) in named {
        if let Some(reason) = refusal {
            return Err(bad_request(format!(
                "`{parameter}` {} {reason}",
                redact_url(url)
            )));
        }
    }
    Ok(())
}

/// Refuses a kick-off that would have HFS present its outbound client
/// identity at a Data Provider the operator has not mapped to the request's
/// tenant (`HFS_BULK_SUBMIT_PROVIDER_TENANTS`), before anything is stored.
/// HFS presents that identity only for an `oauthMetadataUrl` and only with
/// outbound OAuth configured, so a kick-off without either is not checked.
/// With both, the `manifestUrl` is fetched with the token obtained there, so
/// it must be at a location mapped to the tenant as well. The worker checks
/// again, and also checks the token endpoint the metadata names and every
/// manifest output URL.
fn check_provider_tenants(
    req: &SubmitRequest,
    cfg: &BulkSubmitConfig,
    tenant_id: &str,
) -> RestResult<()> {
    if !cfg.outbound_oauth_configured() || req.oauth_metadata_urls.is_empty() {
        return Ok(());
    }
    let bindings = ProviderTenants::parse(&cfg.provider_tenants).unwrap_or_default();
    let named = req
        .oauth_metadata_urls
        .iter()
        .map(|url| ("oauthMetadataUrl", url))
        .chain(req.manifest_url.iter().map(|url| ("manifestUrl", url)));
    for (parameter, url) in named {
        if let Some(reason) = bindings.refusal(url, tenant_id) {
            return Err(RestError::Forbidden {
                message: format!("`{parameter}` {} {reason}", redact_url(url)),
            });
        }
    }
    Ok(())
}

/// Refuses a kick-off that would have HFS present its outbound client
/// identity, on behalf of a client the operator has not listed, at a Data
/// Provider location restricted to listed clients
/// (`HFS_BULK_SUBMIT_PROVIDER_CLIENTS`, #3249), before anything is stored.
/// Checked under the same conditions and for the same URLs as
/// [`check_provider_tenants`]. The client is the token `sub`, the identity
/// recorded as the submission's owner; with authentication disabled there is
/// none, and a restricted location admits no kick-off. The worker checks
/// again against the owner recorded on the submission, for the token
/// endpoint and every manifest output URL too.
fn check_provider_clients(
    req: &SubmitRequest,
    cfg: &BulkSubmitConfig,
    principal: Option<&Principal>,
) -> RestResult<()> {
    if !cfg.outbound_oauth_configured()
        || req.oauth_metadata_urls.is_empty()
        || cfg.provider_clients.is_empty()
    {
        return Ok(());
    }
    let clients =
        ProviderClients::parse(&cfg.provider_clients).map_err(|e| RestError::InternalError {
            message: format!("HFS_BULK_SUBMIT_PROVIDER_CLIENTS is invalid: {e}"),
        })?;
    let client = principal.map(|p| p.subject.as_str());
    let named = req
        .oauth_metadata_urls
        .iter()
        .map(|url| ("oauthMetadataUrl", url))
        .chain(req.manifest_url.iter().map(|url| ("manifestUrl", url)));
    for (parameter, url) in named {
        if let Some(reason) = clients.refusal(url, client) {
            return Err(RestError::Forbidden {
                message: format!("`{parameter}` {} {reason}", redact_url(url)),
            });
        }
    }
    Ok(())
}

/// Refuses a kick-off or status kick-off that names a submitter Identifier
/// its authenticated client is not mapped to (`HFS_BULK_SUBMIT_SUBMITTERS`,
/// #2701), before any submission is looked up or created, so a key cannot be
/// claimed in advance and the answer says nothing about whether it exists.
/// Not checked when no mapping is configured or authentication is disabled.
fn check_submitter_client(
    cfg: &BulkSubmitConfig,
    principal: Option<&Principal>,
    system: Option<&str>,
    value: &str,
) -> RestResult<()> {
    let Some(principal) = principal else {
        return Ok(());
    };
    if cfg.submitters.is_empty() {
        return Ok(());
    }
    let clients =
        SubmitterClients::parse(&cfg.submitters).map_err(|e| RestError::InternalError {
            message: format!("HFS_BULK_SUBMIT_SUBMITTERS is invalid: {e}"),
        })?;
    if clients.permits(&principal.subject, system, value) {
        return Ok(());
    }
    let identifier = format!("{}|{value}", system.unwrap_or(""));
    Err(RestError::Forbidden {
        message: format!(
            "client '{}' may not use submitter '{identifier}': the server operator maps \
             clients to submitter Identifiers in HFS_BULK_SUBMIT_SUBMITTERS ({}={identifier})",
            principal.subject, principal.subject
        ),
    })
}

// ---------------------------------------------------------------------------
// Parameters parsing
// ---------------------------------------------------------------------------

/// The parsed `$bulk-submit` kickoff request.
#[derive(Debug, Default)]
struct SubmitRequest {
    submitter_system: Option<String>,
    submitter_value: String,
    submission_id: String,
    submission_status: String,
    manifest_url: Option<String>,
    replaces_manifest_url: Option<String>,
    output_format: Option<String>,
    fhir_base_url: Option<String>,
    file_request_headers: Vec<(String, String)>,
    oauth_metadata_urls: Vec<String>,
    file_encryption_key: Option<Value>,
    import_directives: Vec<(String, String)>,
    metadata: Vec<(String, String)>,
}

/// Reads a scalar `value[x]` string from a `Parameters.parameter` object.
fn scalar(param: &Value) -> Option<String> {
    param
        .get("valueString")
        .or_else(|| param.get("valueUrl"))
        .or_else(|| param.get("valueUri"))
        .or_else(|| param.get("valueCode"))
        .and_then(|v| v.as_str())
        .map(String::from)
}

/// Reads a named child `part` scalar value from a parameter's `part` array.
fn part_scalar(param: &Value, child: &str) -> Option<String> {
    param
        .get("part")
        .and_then(|p| p.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|c| c.get("name").and_then(|n| n.as_str()) == Some(child))
        })
        .and_then(scalar)
}

/// Reads an `import` / `metadata` parameter's `(parameterUrl, parameterValue)` pair.
///
/// Both child parts are 1..1 in the IG and `parameterUrl` SHALL be an absolute URL,
/// so a malformed directive is a client error rather than something to drop silently.
fn pre_coordinated_part(param: &Value, kind: &str) -> RestResult<(String, String)> {
    let url = part_scalar(param, "parameterUrl")
        .ok_or_else(|| bad_request(format!("`{kind}.parameterUrl` is required")))?;
    if !url.contains("://") {
        return Err(bad_request(format!(
            "`{kind}.parameterUrl` must be an absolute URL, got '{url}'"
        )));
    }
    let value = part_scalar(param, "parameterValue")
        .ok_or_else(|| bad_request(format!("`{kind}.parameterValue` is required")))?;
    Ok((url, value))
}

/// Validates the `import` directives HFS recognizes and reports the rest.
///
/// A recognized directive with an unusable value is always a `400`. Directives HFS
/// does not recognize are rejected under `Prefer: handling=strict` and ignored
/// (with a warning) otherwise. `metadata` parts carry no processing semantics — HFS
/// retains every one of them verbatim, so none are rejected.
fn validate_import_directives(directives: &[(String, String)], strict: bool) -> RestResult<()> {
    for (url, value) in directives {
        if url == IMPORT_MODE_PARAMETER_URL {
            if ImportMode::parse(value).is_none() {
                return Err(bad_request(format!(
                    "unsupported import mode '{value}' for '{IMPORT_MODE_PARAMETER_URL}' \
                     (expected replace|merge)"
                )));
            }
        } else if strict {
            return Err(bad_request(format!(
                "unrecognized `import` directive '{url}' rejected under Prefer: handling=strict"
            )));
        } else {
            tracing::warn!(
                directive = %url,
                "ignoring unrecognized `import` directive on $bulk-submit kickoff"
            );
        }
    }
    Ok(())
}

/// Parses a `$bulk-submit` `Parameters` body, enforcing the spec's validation SHALLs.
fn parse_submit_request(body: &Value) -> RestResult<SubmitRequest> {
    let params = body
        .get("parameter")
        .and_then(|p| p.as_array())
        .ok_or_else(|| bad_request("request body must be a Parameters resource"))?;

    let mut req = SubmitRequest {
        submission_status: "in-progress".to_string(),
        ..Default::default()
    };
    let mut saw_submitter = false;
    let mut saw_submission_id = false;

    for p in params {
        let Some(name) = p.get("name").and_then(|n| n.as_str()) else {
            continue;
        };
        match name {
            "submitter" => {
                let id = p
                    .get("valueIdentifier")
                    .ok_or_else(|| bad_request("submitter must be a valueIdentifier"))?;
                req.submitter_system = id.get("system").and_then(|v| v.as_str()).map(String::from);
                req.submitter_value = id
                    .get("value")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| bad_request("submitter.value is required"))?
                    .to_string();
                saw_submitter = true;
            }
            "submissionId" => {
                req.submission_id =
                    scalar(p).ok_or_else(|| bad_request("submissionId must be a string"))?;
                saw_submission_id = true;
            }
            "submissionStatus" => {
                // When a Coding is supplied, its system (if present) SHALL be the
                // Bulk Data submission-status system.
                if let Some(coding) = p.get("valueCoding") {
                    if let Some(system) = coding.get("system").and_then(|v| v.as_str()) {
                        if system != SUBMISSION_STATUS_SYSTEM
                            && system != LEGACY_SUBMISSION_STATUS_SYSTEM
                        {
                            return Err(bad_request(format!(
                                "submissionStatus.system must be '{SUBMISSION_STATUS_SYSTEM}', got '{system}'"
                            )));
                        }
                    }
                }
                let code = p
                    .get("valueCoding")
                    .and_then(|c| c.get("code"))
                    .and_then(|v| v.as_str())
                    .map(String::from)
                    .or_else(|| scalar(p));
                if let Some(code) = code {
                    // Providers tracking the pre-STU4 draft (the SMART
                    // reference among them) code these two differently.
                    req.submission_status = match code.as_str() {
                        "complete" => "completed".to_string(),
                        "aborted" => "stopped".to_string(),
                        _ => code,
                    };
                }
            }
            "manifestUrl" => req.manifest_url = scalar(p),
            "replacesManifestUrl" => req.replaces_manifest_url = scalar(p),
            "outputFormat" => req.output_format = scalar(p),
            "fhirBaseUrl" => req.fhir_base_url = scalar(p),
            "oauthMetadataUrl" => {
                if let Some(u) = scalar(p) {
                    req.oauth_metadata_urls.push(u);
                }
            }
            "fileRequestHeader" => {
                if let (Some(h), Some(v)) =
                    (part_scalar(p, "headerName"), part_scalar(p, "headerValue"))
                {
                    if crate::bulk_submit_fetcher::is_refused_file_request_header(&h) {
                        return Err(bad_request(format!(
                            "fileRequestHeader '{h}' is not accepted: a header that routes the \
                             request or frames the transfer is set by the server"
                        )));
                    }
                    req.file_request_headers.push((h, v));
                }
            }
            "fileEncryptionKey" => {
                req.file_encryption_key = Some(p.clone());
            }
            "import" => req
                .import_directives
                .push(pre_coordinated_part(p, "import")?),
            "metadata" => req.metadata.push(pre_coordinated_part(p, "metadata")?),
            _ => {}
        }
    }

    // Validation SHALLs (submit.html).
    if !saw_submitter || req.submitter_value.is_empty() {
        return Err(bad_request("the `submitter` parameter is required"));
    }
    if !saw_submission_id || req.submission_id.is_empty() {
        return Err(bad_request("the `submissionId` parameter is required"));
    }
    let has_status_param = body
        .get("parameter")
        .and_then(|p| p.as_array())
        .map(|a| {
            a.iter()
                .any(|p| p.get("name").and_then(|n| n.as_str()) == Some("submissionStatus"))
        })
        .unwrap_or(false);
    if !has_status_param && req.manifest_url.is_none() {
        return Err(bad_request(
            "at least one of `submissionStatus` and `manifestUrl` must be populated",
        ));
    }
    if req.manifest_url.is_some() && req.fhir_base_url.is_none() {
        return Err(bad_request(
            "`fhirBaseUrl` is required when `manifestUrl` is populated",
        ));
    }
    if !matches!(
        req.submission_status.as_str(),
        "in-progress" | "completed" | "stopped"
    ) {
        return Err(bad_request(format!(
            "invalid submissionStatus '{}' (expected in-progress|completed|stopped)",
            req.submission_status
        )));
    }
    Ok(req)
}

impl SubmitRequest {
    /// The internal submission key: `system|value`.
    fn submitter_key(&self) -> String {
        format!(
            "{}|{}",
            self.submitter_system.as_deref().unwrap_or(""),
            self.submitter_value
        )
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// `POST /$bulk-submit` — synchronous accept (200), enqueues async ingestion.
pub async fn bulk_submit_kickoff_handler<S>(
    State(state): State<AppState<S>>,
    tenant: TenantExtractor,
    request: Request,
) -> RestResult<Response>
where
    S: ResourceStorage + Send + Sync + 'static,
{
    let cfg = state.bulk_submit_config();
    if !cfg.enabled {
        return Err(not_implemented());
    }
    let jobs = state
        .bulk_submit_jobs()
        .ok_or_else(not_implemented)?
        .clone();
    let principal = request.extensions().get::<Principal>().cloned();
    check_submit_scope(principal.as_ref())?;

    if request.method() != Method::POST {
        return Err(RestError::MethodNotAllowed {
            method: request.method().to_string(),
            resource_type: "$bulk-submit".to_string(),
        });
    }

    let request_url = state.public_url_for_request(&tenant, ["$bulk-submit"]);
    // Capture `Prefer: handling=` before consuming the body.
    let strict = request
        .headers()
        .get("prefer")
        .and_then(|v| v.to_str().ok())
        .map(|p| {
            p.split(',')
                .any(|s| s.trim().eq_ignore_ascii_case("handling=strict"))
        })
        .unwrap_or(false);
    let bytes = axum::body::to_bytes(request.into_body(), 4 * 1024 * 1024)
        .await
        .map_err(|e| bad_request(format!("failed to read request body: {e}")))?;
    let body: Value = serde_json::from_slice(&bytes)
        .map_err(|e| bad_request(format!("invalid Parameters JSON: {e}")))?;
    let req = parse_submit_request(&body)?;
    check_submitter_client(
        cfg,
        principal.as_ref(),
        req.submitter_system.as_deref(),
        &req.submitter_value,
    )?;
    check_sources(&req, cfg)?;
    check_provider_tenants(&req, cfg, tenant.tenant_id())?;
    check_provider_clients(&req, cfg, principal.as_ref())?;

    validate_import_directives(&req.import_directives, strict)?;

    let sub_id = SubmissionId::new(req.submitter_key(), req.submission_id.clone());
    let ctx = tenant.context();

    // Whether this request creates the submission (and so already passed the
    // concurrency caps below).
    let mut created = false;
    // Reject further submissions for a terminal submitter+submissionId.
    if let Some(existing_status) = jobs
        .get_submission_status(ctx, &sub_id)
        .await
        .map_err(RestError::from)?
    {
        // An existing submission is continued by its owner only: the key is
        // two client-chosen body values, and everything below (replace,
        // attach, stop, complete) acts on that submission.
        // A non-owner's wildcard needs the bit the kick-off implies: `d` to
        // stop it, as the cancel handler asks; `c` to extend, replace or
        // complete it, as the operation itself asks.
        let wildcard_permission = if req.submission_status == "stopped" {
            SmartPermissions::DELETE
        } else {
            SmartPermissions::CREATE
        };
        let owner = submission_owner(&jobs, ctx, &sub_id).await?;
        if !owns_submission(principal.as_ref(), owner.as_deref(), wildcard_permission) {
            return Err(not_owned(&sub_id));
        }
        if existing_status.is_terminal() {
            // A status-only kick-off that restates the terminal status the
            // submission already has is not a further submission — it is the
            // same close-out arriving twice, and it must answer the same way
            // both times. The Data Provider that sent it may never have seen
            // the first answer (a timed-out request whose server side still
            // committed), and its only safe move is to send it again; a 409
            // there would read as a refusal of a transition that landed
            // (#998). Nothing else is admitted: a manifest, a replacement, or
            // the *other* terminal status stays a conflict.
            let restates = req.manifest_url.is_none()
                && req.replaces_manifest_url.is_none()
                && matches!(
                    (req.submission_status.as_str(), existing_status),
                    ("completed", SubmissionStatus::Complete)
                        | ("stopped", SubmissionStatus::Aborted)
                );
            if restates {
                return kickoff_accepted(&sub_id);
            }
            return Err(RestError::Conflict {
                message: format!(
                    "submission {} is already {} — no further submissions allowed",
                    sub_id, existing_status
                ),
            });
        }
    } else {
        check_submission_caps(jobs.as_ref(), ctx, principal.as_ref(), cfg).await?;
        created = true;
        let requires_token = cfg.requires_access_token != "false";
        jobs.create_submission(ctx, &sub_id, None)
            .await
            .map_err(RestError::from)?;
        jobs.set_submission_kickoff_meta(
            ctx,
            &sub_id,
            principal.as_ref().map(|p| p.subject.as_str()),
            &request_url,
            requires_token,
        )
        .await
        .map_err(RestError::from)?;
    }

    // A drained submission — it has manifests and all are terminal — holds no
    // place under the caps, and a new manifest makes it count again, so it is
    // admitted on the same terms as a new submission. One still awaiting its
    // first manifest, or with a manifest in flight, already holds its place.
    // Checked before `replacesManifestUrl` is applied, so that a refusal
    // changes nothing.
    if !created && req.manifest_url.is_some() {
        let manifests = jobs
            .list_manifests(ctx, &sub_id)
            .await
            .map_err(RestError::from)?;
        let queued = |status: ManifestStatus| {
            matches!(status, ManifestStatus::Pending | ManifestStatus::Processing)
        };
        let drained = !manifests.is_empty() && !manifests.iter().any(|m| queued(m.status));
        if drained {
            check_submission_caps(jobs.as_ref(), ctx, principal.as_ref(), cfg).await?;
        }
        // A submission holds one place under those caps however many
        // manifests it carries, so the manifests it may have queued at once
        // are capped separately. One this kick-off replaces leaves the queue
        // and is not counted.
        let queued_after_replace = manifests
            .iter()
            .filter(|m| {
                queued(m.status)
                    && (req.replaces_manifest_url.is_none()
                        || m.manifest_url != req.replaces_manifest_url)
            })
            .count();
        if queued_after_replace >= cfg.max_queued_manifests_per_submission as usize {
            return Err(RestError::TooManyRequests {
                message: format!(
                    "too many manifests queued on submission {sub_id} (max {})",
                    cfg.max_queued_manifests_per_submission
                ),
                retry_after_secs: Some(cfg.retry_after_secs),
            });
        }
    }

    // replacesManifestUrl: supersede prior manifests with this URL (+ roll back).
    if let Some(replaces) = &req.replaces_manifest_url {
        let replaced = jobs
            .replace_manifest_by_url(ctx, &sub_id, replaces)
            .await
            .map_err(RestError::from)?;
        if !replaced.is_empty() {
            tracing::info!(
                submission = %sub_id,
                count = replaced.len(),
                "marked manifests replaced via replacesManifestUrl"
            );
        }
    }

    // Add the new manifest (if any) and persist its fetch parameters.
    if let Some(manifest_url) = &req.manifest_url {
        // manifestUrl SHALL be unique within submitter+submissionId.
        let dup = jobs
            .list_manifests(ctx, &sub_id)
            .await
            .map_err(RestError::from)?
            .into_iter()
            .any(|m| {
                m.manifest_url.as_deref() == Some(manifest_url.as_str())
                    && m.status != ManifestStatus::Replaced
            });
        if dup {
            return Err(RestError::Conflict {
                message: format!("manifestUrl '{manifest_url}' already submitted"),
            });
        }
        let manifest = jobs
            .add_manifest(
                ctx,
                &sub_id,
                Some(manifest_url),
                req.replaces_manifest_url.as_deref(),
            )
            .await
            .map_err(RestError::from)?;
        jobs.set_manifest_fetch_params(
            ctx,
            &sub_id,
            &manifest.manifest_id,
            ManifestFetchParams {
                fhir_base_url: req.fhir_base_url.as_deref(),
                output_format: req.output_format.as_deref(),
                file_request_headers: &req.file_request_headers,
                oauth_metadata_urls: &req.oauth_metadata_urls,
                file_encryption_key: req.file_encryption_key.as_ref(),
                import_directives: &req.import_directives,
                metadata: &req.metadata,
            },
        )
        .await
        .map_err(RestError::from)?;
    } else if !req.import_directives.is_empty() || !req.metadata.is_empty() {
        // `import`/`metadata` are pre-coordinated with the data they describe; a
        // status-only kickoff carries no manifest for them to attach to.
        tracing::warn!(
            submission = %sub_id,
            "ignoring `import`/`metadata` directives on a kickoff without a manifestUrl"
        );
    }

    // submissionStatus=stopped → abort. This stops the submission: it is marked
    // `aborted` and its pending/processing manifests `failed`. Entries already
    // ingested are kept, not rolled back (#968, #1161).
    if req.submission_status == "stopped" {
        jobs.abort_submission(ctx, &sub_id, "submissionStatus=stopped")
            .await
            .map_err(RestError::from)?;
    }

    // submissionStatus=completed → mark the submission terminal. Per the spec this
    // means "no additional requests are expected for this submitter+submissionId",
    // not "stop processing" — manifests registered by this or an earlier request
    // still drain, and workers keep claiming them (see `claim_next_manifest`, which
    // admits `complete` submissions for exactly this reason). Subsequent kick-offs
    // are rejected by the terminal-status check above.
    if req.submission_status == "completed" {
        jobs.complete_submission(ctx, &sub_id)
            .await
            .map_err(RestError::from)?;
    }

    kickoff_accepted(&sub_id)
}

/// Refuses a kick-off that would start work beyond the concurrency caps: the
/// per-tenant cap, and for a caller without a principal the server-wide one.
///
/// Called whenever a kick-off makes a submission start to count — when it
/// creates one, and when it adds a manifest to a drained one — not for a
/// submission that already holds its place.
async fn check_submission_caps(
    jobs: &dyn helios_persistence::core::BulkSubmitJobStore,
    ctx: &TenantContext,
    principal: Option<&Principal>,
    cfg: &BulkSubmitConfig,
) -> RestResult<()> {
    // Per-tenant concurrency cap.
    let active = jobs
        .count_active_submissions(ctx)
        .await
        .map_err(RestError::from)?;
    if active >= cfg.max_concurrent_per_tenant as u64 {
        return Err(RestError::TooManyRequests {
            message: format!(
                "too many concurrent submissions for this tenant (max {})",
                cfg.max_concurrent_per_tenant
            ),
            // A slot frees when an in-flight submission finishes, which no
            // one can time; the advertised poll cadence is the best hint
            // available and keeps retries off a tight loop.
            retry_after_secs: Some(cfg.retry_after_secs),
        });
    }
    // Server-wide concurrency cap for a caller without a principal, whose
    // tenant is whatever it named.
    if principal.is_none() {
        let active = jobs
            .count_active_submissions_all_tenants()
            .await
            .map_err(RestError::from)?;
        if active >= cfg.max_concurrent_anonymous as u64 {
            return Err(RestError::TooManyRequests {
                message: format!(
                    "too many concurrent submissions across all tenants for requests without authentication (max {})",
                    cfg.max_concurrent_anonymous
                ),
                retry_after_secs: Some(cfg.retry_after_secs),
            });
        }
    }
    Ok(())
}

/// The `200` a `$bulk-submit` kick-off answers once it has been applied.
fn kickoff_accepted(sub_id: &SubmissionId) -> RestResult<Response> {
    let oo = json!({
        "resourceType": "OperationOutcome",
        "issue": [{
            "severity": "information",
            "code": "informational",
            "details": { "text": format!("submission {sub_id} accepted") }
        }]
    });
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/fhir+json")
        .body(Body::from(serde_json::to_vec(&oo).unwrap_or_default()))
        .map_err(|e| RestError::InternalError {
            message: e.to_string(),
        })
}

/// `POST /$bulk-submit-status` — returns a `Content-Location` poll URL (202).
pub async fn bulk_submit_status_kickoff_handler<S>(
    State(state): State<AppState<S>>,
    tenant: TenantExtractor,
    request: Request,
) -> RestResult<Response>
where
    S: ResourceStorage + Send + Sync + 'static,
{
    let cfg = state.bulk_submit_config();
    if !cfg.enabled {
        return Err(not_implemented());
    }
    let jobs = state
        .bulk_submit_jobs()
        .ok_or_else(not_implemented)?
        .clone();
    let principal = request.extensions().get::<Principal>().cloned();
    check_submit_scope(principal.as_ref())?;

    let bytes = axum::body::to_bytes(request.into_body(), 1024 * 1024)
        .await
        .map_err(|e| bad_request(format!("failed to read request body: {e}")))?;
    let body: Value = serde_json::from_slice(&bytes)
        .map_err(|e| bad_request(format!("invalid Parameters JSON: {e}")))?;
    let (system, value, submission_id) = parse_status_request(&body)?;
    check_submitter_client(cfg, principal.as_ref(), system.as_deref(), &value)?;
    let sub_id = SubmissionId::new(
        format!("{}|{value}", system.as_deref().unwrap_or("")),
        submission_id,
    );
    let ctx = tenant.context();

    jobs.get_submission_status(ctx, &sub_id)
        .await
        .map_err(RestError::from)?
        .ok_or_else(|| not_owned(&sub_id))?;
    let owner = submission_owner(&jobs, ctx, &sub_id).await?;
    if !owns_submission(principal.as_ref(), owner.as_deref(), SmartPermissions::READ) {
        return Err(not_owned(&sub_id));
    }

    let token = jobs
        .ensure_poll_token(ctx, &sub_id)
        .await
        .map_err(RestError::from)?;
    let status_url = state.public_url_for_request(&tenant, ["bulk-submit-status", token.as_str()]);
    Response::builder()
        .status(StatusCode::ACCEPTED)
        .header("Content-Location", status_url)
        .body(Body::empty())
        .map_err(|e| RestError::InternalError {
            message: e.to_string(),
        })
}

/// Parses a `$bulk-submit-status` body into
/// `(submitter.system, submitter.value, submissionId)`.
fn parse_status_request(body: &Value) -> RestResult<(Option<String>, String, String)> {
    let params = body
        .get("parameter")
        .and_then(|p| p.as_array())
        .ok_or_else(|| bad_request("request body must be a Parameters resource"))?;
    let mut system = None;
    let mut value = None;
    let mut submission_id = None;
    let mut output_format: Option<String> = None;
    for p in params {
        match p.get("name").and_then(|n| n.as_str()) {
            Some("submitter") => {
                if let Some(id) = p.get("valueIdentifier") {
                    system = id.get("system").and_then(|v| v.as_str()).map(String::from);
                    value = id.get("value").and_then(|v| v.as_str()).map(String::from);
                }
            }
            Some("submissionId") => submission_id = scalar(p),
            Some("_outputFormat") => output_format = scalar(p),
            _ => {}
        }
    }
    // Only NDJSON status files are produced; reject any other requested format.
    if let Some(fmt) = output_format.as_deref() {
        if !matches!(
            fmt,
            "application/fhir+ndjson" | "application/ndjson" | "ndjson"
        ) {
            return Err(bad_request(format!(
                "unsupported _outputFormat '{fmt}' (only NDJSON is produced)"
            )));
        }
    }
    let value = value.ok_or_else(|| bad_request("submitter.value is required"))?;
    let submission_id = submission_id.ok_or_else(|| bad_request("submissionId is required"))?;
    Ok((system, value, submission_id))
}

/// Parses the 1-based `?page=N` status-manifest page selector; absent → page 1.
fn parse_page_param(query: Option<&str>) -> RestResult<usize> {
    let pairs = parse_query_pairs(query);
    match first_value(&pairs, PAGE_PARAM) {
        None => Ok(1),
        Some(raw) => raw
            .parse::<usize>()
            .ok()
            .filter(|n| *n >= 1)
            .ok_or_else(|| bad_request(format!("invalid page '{raw}' (expected an integer >= 1)"))),
    }
}

/// `GET /bulk-submit-status/{poll_token}` — poll / fetch the status manifest.
///
/// The manifest's `output` / `outcome` / `deleted` entries are paginated at
/// `manifest_page_size` entries per page; when more remain, the response carries a
/// `link[]` entry with `relation: next` pointing at `?page=N+1` on this same URL
/// (per <https://build.fhir.org/ig/HL7/bulk-data/en/submit.html>). Every other
/// manifest field repeats identically on each page, as the spec requires.
pub async fn bulk_submit_poll_handler<S>(
    State(state): State<AppState<S>>,
    Path(token): Path<String>,
    tenant: TenantExtractor,
    PeerIp(peer): PeerIp,
    request: Request,
) -> RestResult<Response>
where
    S: ResourceStorage + Send + Sync + 'static,
{
    let cfg = state.bulk_submit_config();
    if !cfg.enabled {
        return Err(not_implemented());
    }
    let jobs = state
        .bulk_submit_jobs()
        .ok_or_else(not_implemented)?
        .clone();
    let output = state
        .bulk_submit_output()
        .ok_or_else(not_implemented)?
        .clone();
    let principal = request.extensions().get::<Principal>().cloned();
    check_submit_scope(principal.as_ref())?;

    // Throttle before any job-store work: a client ignoring the advertised
    // Retry-After should cost a cheap 429, not a round trip per poll, and so
    // should a client that has run through its budget of unknown tokens.
    let peer = peer.map(|ip| crate::extractors::rate_limit_peer(ip, state.config()));
    check_poll_miss_ceiling(cfg, principal.as_ref(), peer)?;
    check_poll_rate_limit(cfg, &token, principal.as_ref(), peer)?;

    let Some(target) = jobs
        .resolve_poll_token(&token)
        .await
        .map_err(RestError::from)?
    else {
        return Err(poll_miss(cfg, principal.as_ref(), peer, &token));
    };
    if !owns_submission(
        principal.as_ref(),
        target.owner_subject.as_deref(),
        SmartPermissions::READ,
    ) || target.tenant.tenant_id().as_str() != tenant.tenant_id()
    {
        return Err(poll_miss(cfg, principal.as_ref(), peer, &token));
    }
    let ctx = &target.tenant;
    let sub_id = &target.submission_id;
    let page = parse_page_param(request.uri().query())?;

    let status = jobs
        .get_submission_status(ctx, sub_id)
        .await
        .map_err(RestError::from)?
        .ok_or_else(|| RestError::NotFound {
            resource_type: "bulk-submit-status".to_string(),
            id: token.clone(),
        })?;

    let manifests = jobs
        .list_manifests(ctx, sub_id)
        .await
        .map_err(RestError::from)?;
    let all_terminal = manifests.iter().all(|m| m.status.is_terminal());
    let stopped = status == SubmissionStatus::Aborted;

    if !all_terminal && !stopped {
        // Byte-level progress when the workers know every file's size: the
        // percentage then moves *while* a file streams in, instead of jumping
        // 0 → 100 on a single-manifest submission. A manifest with an unknown
        // total (sizeless stream) contributes nothing to either sum, and when
        // no totals are known at all the manifest-count fraction remains the
        // fallback. Capped at 99 — 100 is reserved for the terminal manifest.
        let bytes_total: u64 = manifests.iter().map(|m| m.bytes_total).sum();
        let bytes_done: u64 = manifests
            .iter()
            .map(|m| {
                if m.status.is_terminal() {
                    m.bytes_total
                } else {
                    m.bytes_processed.min(m.bytes_total)
                }
            })
            .sum();
        let pct = if bytes_total > 0 {
            (((bytes_done as u128 * 100) / bytes_total as u128) as u64).min(99) as usize
        } else if manifests.is_empty() {
            0
        } else {
            (manifests.iter().filter(|m| m.status.is_terminal()).count() * 100) / manifests.len()
        };
        // A `processing` manifest whose lease expired several lease-durations
        // ago has a worker that stopped heartbeating and no healthy worker
        // reclaiming it (#646). Say so: the old answer was a quiet
        // "processing" forever, indistinguishable from progress. State is not
        // mutated — a remote worker deployment may still legitimately pick
        // the manifest back up, and the reclaim path stays the authority.
        let stall_after = chrono::Duration::seconds((cfg.lease_duration_secs as i64) * 3);
        let now = chrono::Utc::now();
        let stalled = manifests.iter().any(|m| {
            m.status == helios_persistence::core::ManifestStatus::Processing
                && m.lease_expiry.is_some_and(|e| now - e > stall_after)
        });
        // The entry counter complements the percentage with absolute volume,
        // and carries the progress alone when no byte totals are known (#790).
        let entries: u64 = manifests.iter().map(|m| m.processed_entries).sum();
        // The pre-ingest window (#953): claiming a manifest, fetching the
        // remote Bulk Export Manifest, and HEAD-ing its output files all happen
        // before a single NDJSON byte or entry is counted, so every one of them
        // used to poll as a flat "processing 0% complete" — indistinguishable
        // from a wedged job. The vocabulary below names that window instead.
        //
        // Ordering matters, and is deliberately "real numbers first": the
        // stall warning, the entry counter, and any non-zero percentage all
        // outrank the phase. That is what makes a *stale* phase harmless — a
        // worker that reported `Downloading` and then never cleared it has its
        // text taken over by rules 2-3 the moment its counters move, so the
        // phase is only ever rendered while those counters are still zero.
        //
        // CRITICAL: none of the pre-ingest strings may begin with `processing `
        // in any case. The UI's `progress_percent` parser matches that prefix
        // case-insensitively (it has to: #954 capitalized this handler's
        // wording, and foreign recipients still send the lowercase form), then
        // reads the digits after it as a *determinate* percentage and switches
        // the bar out of its indeterminate state. Mixing the two was the
        // regression of #827, so indeterminate phases must stay lexically
        // distinct from that prefix.
        // The manifest whose phase speaks for the submission: a status header
        // is a single line, and the manifest a worker is actually inside is
        // the interesting one. Hence the first non-terminal manifest carrying
        // a phase.
        let phase_manifest = manifests
            .iter()
            .filter(|m| !m.status.is_terminal())
            .find(|m| m.phase.is_some());
        // "All files in" (#1218) is the one phase that stays interesting after
        // the counters move — it is what separates a long tail of downloads
        // from the manifest's own wind-down (receipts, artifacts, reindex). It
        // therefore rides along as a suffix on the counter line instead of
        // being outranked into silence like the other phases.
        let downloaded = phase_manifest.and_then(|m| match m.phase {
            Some(ManifestPhase::Downloaded) if m.files_total > 0 => Some(format!(
                "Downloaded {} of {} files",
                m.files_done, m.files_total
            )),
            _ => None,
        });
        let downloaded_suffix = downloaded
            .as_deref()
            .map(|d| format!(" - {d}"))
            .unwrap_or_default();
        let progress = if stalled {
            tracing::warn!(
                submission = %sub_id,
                "bulk-submit ingestion appears stalled: a processing manifest's \
                 worker lease expired without renewal or reclaim"
            );
            format!("Stalled at {pct}% - a worker stopped without handoff; see server logs")
        } else if entries > 0 {
            // Operator-facing wording (#954): the percentage is byte progress,
            // the count is FHIR resources written to the store ("written", not
            // "searchable" — under deferred indexing search follows the
            // per-manifest reindex).
            //
            // ASCII only, and the separator is a plain hyphen for that reason
            // alone. This sentence is a *header* value, and RFC 9110 §5.5
            // leaves anything outside US-ASCII as opaque obs-text with no
            // defined meaning; strict clients reject it outright rather than
            // guess a charset. The em dash this used to carry made
            // `HeaderValue::to_str()` fail, so HFS's own Import page fell back
            // to a bare "in progress" the instant the counter became non-zero —
            // the number #969 exists to show was invisible exactly when it had
            // something to say.
            format!(
                "Processing {pct}% - {} Resources written{downloaded_suffix}",
                group_thousands(entries)
            )
        } else if pct > 0 {
            format!("Processing {pct}%{downloaded_suffix}")
        } else if !manifests.is_empty()
            && manifests
                .iter()
                .all(|m| m.status == ManifestStatus::Pending)
        {
            // Nothing claimed yet: the submission is queued, not slow. (The
            // emptiness guard is belt-and-braces — an empty manifest list is
            // vacuously `all_terminal` and never reaches this branch.)
            //
            // With the in-process pool running, an idle worker claims within
            // its two-second idle sleep, so this reads as a moment in a queue
            // rather than a wait on something scarce. With the pool disabled
            // nothing in this process will ever claim it, and the operator
            // needs to hear that an external worker is the missing piece.
            if cfg.disable_local_worker {
                "Queued - waiting for an external worker".to_string()
            } else {
                "Queued - starting shortly".to_string()
            }
        } else {
            // A worker holds a manifest but has not produced a countable byte.
            phase_manifest
                .and_then(|m| match m.phase {
                    Some(ManifestPhase::ReadingManifest) => Some("Reading manifest".to_string()),
                    // `files_total == 0` means the denominator is not known yet
                    // (the manifest has not been parsed, or advertised no
                    // output). Fall through rather than emit "of 0 files".
                    Some(ManifestPhase::Sizing) if m.files_total > 0 => Some(format!(
                        "Sizing {} of {} files",
                        m.files_done, m.files_total
                    )),
                    Some(ManifestPhase::Downloading) if m.files_total > 0 => Some(format!(
                        "Downloading file {} of {}",
                        m.files_done, m.files_total
                    )),
                    // Every file was empty (or the counters never flushed):
                    // still worth saying that the downloads are behind us.
                    Some(ManifestPhase::Downloaded) => downloaded.clone(),
                    _ => None,
                })
                .unwrap_or_else(|| format!("Processing {pct}%"))
        };
        // Poll cadence follows the phase. The pre-ingest phases each last
        // seconds, so a client honouring the ingest cadence (two minutes by
        // default) would sleep through every one of them and the #953 reports
        // would never reach a screen — the Import page showed the queued text
        // for the whole first window. Advertise the short cadence until the
        // first byte or entry is counted, then fall back to the long one.
        // A stall keeps the long cadence: nothing is about to change.
        let pre_ingest = !stalled && entries == 0 && pct == 0;
        let retry_after = if pre_ingest {
            cfg.effective_pre_ingest_retry_after_secs()
        } else {
            cfg.retry_after_secs
        };
        return Response::builder()
            .status(StatusCode::ACCEPTED)
            .header("X-Progress", progress)
            .header("Retry-After", retry_after.to_string())
            .body(Body::empty())
            .map_err(|e| RestError::InternalError {
                message: e.to_string(),
            });
    }

    // Build the status manifest from recorded artifacts.
    let transaction_time = jobs
        .ensure_transaction_time(ctx, sub_id)
        .await
        .map_err(RestError::from)?;
    let files = jobs
        .list_submit_files(ctx, sub_id)
        .await
        .map_err(RestError::from)?;
    let ttl = Duration::from_secs(cfg.file_url_ttl_secs);

    // Resolve and validate the complete visible set before slicing so a route
    // collision cannot make pagination non-deterministic.
    let resolved_files = resolve_visible_submit_artifacts(ctx, sub_id, &files)?;

    // Slice the artifact rows into the requested page. Backends return them in a
    // stable order (`ORDER BY id`) and rows are append-only until the whole
    // submission is deleted, so a given page is the same set across polls.
    let page_size = cfg.manifest_page_size as usize;
    let total_pages = if page_size == 0 {
        1
    } else {
        files.len().div_ceil(page_size).max(1)
    };
    if page > total_pages {
        return Err(RestError::NotFound {
            resource_type: "bulk-submit-status".to_string(),
            id: format!("{token}?{PAGE_PARAM}={page}"),
        });
    }
    let start = if page_size == 0 {
        0
    } else {
        (page - 1) * page_size
    };
    let page_artifacts = if page_size == 0 {
        &resolved_files[..]
    } else {
        &resolved_files[start..(start + page_size).min(resolved_files.len())]
    };

    let mut output_arr = Vec::new();
    let mut outcome_arr = Vec::new();
    let mut deleted_arr = Vec::new();
    // `requiresAccessToken` describes whether retrieving *any* file requires a
    // token. Seed from the configured posture, then OR in each file — never let a
    // single open file clear a token requirement set by another file or the config.
    // The posture an output store returns is store-wide, not per-artifact, so this
    // stays identical on every page even though each page sees a different slice.
    let mut requires_token = cfg.requires_access_token == "true";

    for artifact in page_artifacts {
        let f = artifact.row;
        let dl = output
            .download_url(&artifact.key, ttl)
            .await
            .map_err(RestError::from)?;
        // HFS-served artifacts (local-fs) MUST be advertised on the
        // `/bulk-submit-file/{poll_token}/{part}` surface so downloads are gated by
        // submit ownership + `system/bulk-submit` — never the export-file surface.
        // Pre-signed URLs (S3) are capability URLs and are used as-is.
        requires_token |= dl.requires_access_token;
        let url = advertised_download_url(&dl, || {
            state.public_url_for_request(
                &tenant,
                [
                    "bulk-submit-file",
                    token.as_str(),
                    artifact.route_part.as_str(),
                ],
            )
        });
        let url = serde_json::Value::String(url);
        match f.file_type.as_str() {
            "output" => {
                let mut entry = json!({
                    "url": url,
                    "count": f.line_count,
                    "fileSize": f.byte_count,
                });
                if let Some(rt) = &f.resource_type {
                    entry["type"] = json!(rt);
                }
                if let Some(mu) = &f.manifest_url {
                    entry["manifestUrl"] = json!(mu);
                }
                output_arr.push(entry);
            }
            "error" => {
                let mut entry = json!({
                    "url": url,
                    "count": f.line_count,
                    "fileSize": f.byte_count,
                    "manifestUrl": f.manifest_url.clone().unwrap_or_default(),
                });
                if let Some(cs) = &f.count_severity {
                    entry["countSeverity"] = severity_array(cs);
                }
                outcome_arr.push(entry);
            }
            "deleted" => {
                deleted_arr.push(json!({
                    "url": url,
                    "count": f.line_count,
                    "fileSize": f.byte_count,
                }));
            }
            _ => {}
        }
    }

    // A single `next` link chains to the following page; the last page has none.
    let mut link_arr = Vec::new();
    if page < total_pages {
        let query = format!("{PAGE_PARAM}={}", page + 1);
        link_arr.push(json!({
            "relation": "next",
            "url": state.public_url_for_request_with_query(
                &tenant,
                ["bulk-submit-status", token.as_str()],
                Some(&query),
            ),
        }));
    }

    let manifest = json!({
        "submissionId": sub_id.submission_id,
        "transactionTime": transaction_time.to_rfc3339(),
        "requiresAccessToken": requires_token,
        "outputFormat": "application/fhir+ndjson",
        "output": output_arr,
        "outcome": outcome_arr,
        "deleted": deleted_arr,
        "link": link_arr,
    });
    let body = serde_json::to_vec(&manifest).map_err(|e| RestError::InternalError {
        message: e.to_string(),
    })?;
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Body::from(body))
        .map_err(|e| RestError::InternalError {
            message: e.to_string(),
        })
}

/// Converts a stored `count_severity` object into the manifest `countSeverity` array.
fn severity_array(cs: &Value) -> Value {
    let mut arr = Vec::new();
    if let Some(obj) = cs.as_object() {
        for (code, count) in obj {
            arr.push(json!({ "code": code, "count": count }));
        }
    }
    Value::Array(arr)
}

/// `DELETE /bulk-submit-status/{poll_token}` — cancel + delete a submission.
pub async fn bulk_submit_cancel_handler<S>(
    State(state): State<AppState<S>>,
    Path(token): Path<String>,
    tenant: TenantExtractor,
    PeerIp(peer): PeerIp,
    request: Request,
) -> RestResult<Response>
where
    S: ResourceStorage + Send + Sync + 'static,
{
    let cfg = state.bulk_submit_config();
    if !cfg.enabled {
        return Err(not_implemented());
    }
    let jobs = state
        .bulk_submit_jobs()
        .ok_or_else(not_implemented)?
        .clone();
    let output = state
        .bulk_submit_output()
        .ok_or_else(not_implemented)?
        .clone();
    let principal = request.extensions().get::<Principal>().cloned();
    check_submit_scope(principal.as_ref())?;

    let peer = peer.map(|ip| crate::extractors::rate_limit_peer(ip, state.config()));
    check_poll_miss_ceiling(cfg, principal.as_ref(), peer)?;

    let Some(target) = jobs
        .resolve_poll_token(&token)
        .await
        .map_err(RestError::from)?
    else {
        return Err(token_miss(
            cfg,
            principal.as_ref(),
            peer,
            "bulk-submit-status",
            token,
        ));
    };
    if !owns_submission(
        principal.as_ref(),
        target.owner_subject.as_deref(),
        SmartPermissions::DELETE,
    ) || target.tenant.tenant_id().as_str() != tenant.tenant_id()
    {
        return Err(token_miss(
            cfg,
            principal.as_ref(),
            peer,
            "bulk-submit-status",
            token,
        ));
    }
    let ctx = &target.tenant;
    let sub_id = &target.submission_id;

    // Cooperative cancel: marks the submission `aborted` and its pending/processing
    // manifests `failed`. Already-ingested entries are kept, not rolled back.
    let _ = jobs
        .abort_submission(ctx, sub_id, "cancelled via DELETE")
        .await;
    // Remove output-store artifacts, then their rows; then clear the poll token.
    let _ = output
        .delete_job_outputs(ctx, &submission_output_job_id(sub_id))
        .await;
    let _ = jobs.delete_submission_artifacts(ctx, sub_id).await;
    jobs.clear_poll_token(ctx, sub_id)
        .await
        .map_err(RestError::from)?;

    Response::builder()
        .status(StatusCode::ACCEPTED)
        .body(Body::empty())
        .map_err(|e| RestError::InternalError {
            message: e.to_string(),
        })
}

/// `GET /bulk-submit-file/{poll_token}/{part}` — serve an HFS-hosted artifact.
pub async fn bulk_submit_file_handler<S>(
    State(state): State<AppState<S>>,
    Path((token, part)): Path<(String, String)>,
    tenant: TenantExtractor,
    PeerIp(peer): PeerIp,
    request: Request,
) -> RestResult<Response>
where
    S: ResourceStorage + Send + Sync + 'static,
{
    let cfg = state.bulk_submit_config();
    if !cfg.enabled {
        return Err(not_implemented());
    }
    let jobs = state
        .bulk_submit_jobs()
        .ok_or_else(not_implemented)?
        .clone();
    let output = state
        .bulk_submit_output()
        .ok_or_else(not_implemented)?
        .clone();
    let principal = request.extensions().get::<Principal>().cloned();
    check_submit_scope(principal.as_ref())?;

    let peer = peer.map(|ip| crate::extractors::rate_limit_peer(ip, state.config()));
    check_poll_miss_ceiling(cfg, principal.as_ref(), peer)?;

    let Some(target) = jobs
        .resolve_poll_token(&token)
        .await
        .map_err(RestError::from)?
    else {
        return Err(token_miss(
            cfg,
            principal.as_ref(),
            peer,
            "bulk-submit-file",
            format!("{token}/{part}"),
        ));
    };
    if !owns_submission(
        principal.as_ref(),
        target.owner_subject.as_deref(),
        SmartPermissions::READ,
    ) || target.tenant.tenant_id().as_str() != tenant.tenant_id()
    {
        return Err(token_miss(
            cfg,
            principal.as_ref(),
            peer,
            "bulk-submit-file",
            format!("{token}/{part}"),
        ));
    }
    let ctx = &target.tenant;
    let sub_id = &target.submission_id;

    // Resolve the requested route exactly once. A duplicate route is an
    // ambiguous stored artifact, so it is reported as missing rather than
    // allowing first-row ordering to choose a file.
    let files = jobs
        .list_submit_files(ctx, sub_id)
        .await
        .map_err(RestError::from)?;
    let resolved_files = resolve_submit_artifacts(ctx, sub_id, &files)?;
    let mut matches = resolved_files
        .into_iter()
        .filter(|artifact| artifact.route_part == part);
    let matched = matches.next().ok_or_else(|| RestError::NotFound {
        resource_type: "bulk-submit-file".to_string(),
        id: format!("{token}/{part}"),
    })?;
    if matches.next().is_some() {
        return Err(RestError::NotFound {
            resource_type: "bulk-submit-file".to_string(),
            id: format!("{token}/{part}"),
        });
    }
    let mut reader = output
        .open_reader(&matched.key)
        .await
        .map_err(RestError::from)?;
    let mut bytes = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut bytes)
        .await
        .map_err(|e| RestError::InternalError {
            message: format!("failed to read submit file: {e}"),
        })?;
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/fhir+ndjson")
        .body(Body::from(bytes))
        .map_err(|e| RestError::InternalError {
            message: e.to_string(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    use helios_persistence::tenant::{TenantId, TenantPermissions};

    fn submit_file_row(
        file_type: &str,
        resource_type: Option<&str>,
        manifest_id: Option<&str>,
        legacy_locator: bool,
        file_path: &str,
    ) -> SubmitFileRow {
        SubmitFileRow {
            manifest_url: Some("https://provider/manifest.json".to_string()),
            file_type: file_type.to_string(),
            resource_type: resource_type.map(str::to_string),
            part_index: 0,
            fencing_token: 1,
            manifest_id: manifest_id.map(str::to_string),
            legacy_locator,
            file_path: file_path.to_string(),
            line_count: 1,
            byte_count: 1,
            count_severity: None,
        }
    }

    fn test_tenant() -> TenantContext {
        TenantContext::new(
            TenantId::new("test-tenant"),
            TenantPermissions::full_access(),
        )
    }

    #[test]
    fn legacy_routes_reject_ambiguous_resource_parts() {
        let tenant = test_tenant();
        let submission_id = SubmissionId::new("http://ehr|ehr-1", "it-1");
        let rows = vec![
            submit_file_row(
                "output",
                Some("OperationOutcome"),
                None,
                true,
                "legacy-output",
            ),
            submit_file_row(
                "error",
                Some("OperationOutcome"),
                None,
                true,
                "legacy-error",
            ),
        ];
        let result = resolve_visible_submit_artifacts(&tenant, &submission_id, &rows);
        assert!(matches!(result, Err(RestError::InternalError { .. })));
    }

    #[test]
    fn one_unambiguous_legacy_row_resolves_to_the_legacy_route() {
        let tenant = test_tenant();
        let submission_id = SubmissionId::new("http://ehr|ehr-1", "it-1");
        let rows = vec![submit_file_row(
            "output",
            Some("OperationOutcome"),
            None,
            true,
            "legacy-output",
        )];

        let resolved = resolve_visible_submit_artifacts(&tenant, &submission_id, &rows)
            .expect("unambiguous legacy row");

        assert_eq!(resolved[0].route_part, "OperationOutcome-0");
        assert_eq!(
            resolved[0].key.job_id.as_str(),
            submission_output_job_id(&submission_id).as_str()
        );
    }

    #[test]
    fn malformed_new_rows_do_not_use_legacy_fallback() {
        let tenant = test_tenant();
        let submission_id = SubmissionId::new("http://ehr|ehr-1", "it-1");
        let rows = vec![submit_file_row(
            "output",
            Some("OperationOutcome"),
            Some("manifest-a"),
            false,
            "not-a-submit-v1-locator",
        )];
        let result = resolve_submit_artifacts(&tenant, &submission_id, &rows);
        assert!(matches!(result, Err(RestError::InternalError { .. })));
    }

    #[test]
    fn group_thousands_groups_digits_from_the_right() {
        assert_eq!(group_thousands(0), "0");
        assert_eq!(group_thousands(7), "7");
        assert_eq!(group_thousands(999), "999");
        assert_eq!(group_thousands(1_000), "1,000");
        assert_eq!(group_thousands(609_191), "609,191");
        assert_eq!(group_thousands(14_709_697), "14,709,697");
        assert_eq!(group_thousands(100_000_000), "100,000,000");
    }

    #[test]
    fn presigned_download_url_is_preserved_byte_for_byte() {
        let url = "https://s3.example/object?X-Amz-Signature=a%2Fb&x=1";
        let download = DownloadUrl {
            url: url.to_string(),
            requires_access_token: false,
        };
        assert_eq!(external_download_url(&download).as_deref(), Some(url));
        assert_eq!(
            advertised_download_url(&download, || "https://fallback.example".to_string()),
            url
        );

        let protected = DownloadUrl {
            url: "internal://artifact".to_string(),
            requires_access_token: true,
        };
        assert_eq!(
            advertised_download_url(&protected, || "https://public.example/artifact".to_string()),
            "https://public.example/artifact"
        );
    }

    fn param(name: &str, key: &str, val: Value) -> Value {
        json!({ "name": name, key: val })
    }

    #[test]
    fn test_parse_minimal_valid() {
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                param("submitter", "valueIdentifier", json!({"system": "http://ehr", "value": "ehr-1"})),
                param("submissionId", "valueString", json!("sub-1")),
                param("manifestUrl", "valueUrl", json!("https://p/manifest.json")),
                param("fhirBaseUrl", "valueUrl", json!("https://p/fhir")),
            ]
        });
        let req = parse_submit_request(&body).expect("valid");
        assert_eq!(req.submitter_value, "ehr-1");
        assert_eq!(req.submission_id, "sub-1");
        assert_eq!(req.submitter_key(), "http://ehr|ehr-1");
        assert_eq!(req.submission_status, "in-progress");
    }

    /// Providers on the pre-STU4 draft (the SMART reference among them) code
    /// the status against the old ValueSet URL with `complete`/`aborted`.
    /// Both are accepted and normalized onto the spec vocabulary.
    #[test]
    fn test_parse_legacy_status_vocabulary() {
        for (legacy, normalized) in [("complete", "completed"), ("aborted", "stopped")] {
            let body = json!({
                "resourceType": "Parameters",
                "parameter": [
                    param("submitter", "valueIdentifier", json!({"system": "http://ehr", "value": "ehr-1"})),
                    param("submissionId", "valueString", json!("sub-1")),
                    param("submissionStatus", "valueCoding", json!({
                        "system": LEGACY_SUBMISSION_STATUS_SYSTEM,
                        "code": legacy
                    })),
                ]
            });
            let req = parse_submit_request(&body).expect("legacy accepted");
            assert_eq!(req.submission_status, normalized);
        }
        // An unknown system is still rejected.
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                param("submitter", "valueIdentifier", json!({"system": "http://ehr", "value": "ehr-1"})),
                param("submissionId", "valueString", json!("sub-1")),
                param("submissionStatus", "valueCoding", json!({
                    "system": "http://example.org/other", "code": "completed"
                })),
            ]
        });
        assert!(parse_submit_request(&body).is_err());
    }

    #[test]
    fn test_requires_submitter_and_submission_id() {
        let body = json!({"resourceType": "Parameters", "parameter": [
            param("submissionId", "valueString", json!("s")),
            param("submissionStatus", "valueCoding", json!({"code": "completed"})),
        ]});
        assert!(parse_submit_request(&body).is_err()); // missing submitter

        let body = json!({"resourceType": "Parameters", "parameter": [
            param("submitter", "valueIdentifier", json!({"value": "e"})),
            param("submissionStatus", "valueCoding", json!({"code": "completed"})),
        ]});
        assert!(parse_submit_request(&body).is_err()); // missing submissionId
    }

    #[test]
    fn test_at_least_one_of_status_or_manifest() {
        // Neither submissionStatus nor manifestUrl → 400.
        let body = json!({"resourceType": "Parameters", "parameter": [
            param("submitter", "valueIdentifier", json!({"value": "e"})),
            param("submissionId", "valueString", json!("s")),
        ]});
        assert!(parse_submit_request(&body).is_err());
    }

    #[test]
    fn test_check_sources_confines_the_kickoff_urls_to_the_trusted_providers() {
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "submitter", "valueIdentifier": {"system": "http://ehr", "value": "ehr-1"}},
                {"name": "submissionId", "valueString": "s1"},
                {"name": "manifestUrl", "valueUrl": "https://provider.example/manifest.json?sig=secret123"},
                {"name": "fhirBaseUrl", "valueUrl": "https://provider.example/fhir"},
                {"name": "oauthMetadataUrl", "valueUrl": "https://auth.example/.well-known/smart-configuration"}
            ]
        });
        let req = parse_submit_request(&body).expect("valid");
        let refusal = |trusted: &[&str]| {
            let cfg = BulkSubmitConfig {
                trusted_providers: trusted.iter().map(|s| s.to_string()).collect(),
                ..BulkSubmitConfig::default()
            };
            match check_sources(&req, &cfg) {
                Ok(()) => None,
                Err(RestError::BadRequest { message }) => Some(message),
                Err(other) => panic!("expected a 400, got {other:?}"),
            }
        };

        assert_eq!(refusal(&[]), None, "no list permits every origin");
        assert_eq!(
            refusal(&["https://provider.example", "https://auth.example"]),
            None
        );

        let err = refusal(&["https://provider.example"]).expect("the metadata origin is unlisted");
        assert!(err.contains("oauthMetadataUrl"), "{err}");
        assert!(err.contains("HFS_BULK_SUBMIT_TRUSTED_PROVIDERS"), "{err}");

        let err = refusal(&["https://auth.example"]).expect("the manifest origin is unlisted");
        assert!(err.contains("manifestUrl"), "{err}");
        assert!(!err.contains("secret123"), "{err}");

        // A destination serves the manifest, not the metadata (#3632).
        assert_eq!(
            refusal(&["https://auth.example=>https://provider.example"]),
            None
        );
        let err = refusal(&["https://provider.example=>https://auth.example"])
            .expect("the metadata origin is only a destination");
        assert!(err.contains("oauthMetadataUrl"), "{err}");
        assert!(err.contains("only as a destination"), "{err}");
        assert_eq!(
            refusal(&[
                "https://provider.example=>https://auth.example",
                "https://auth.example"
            ]),
            None,
            "listed bare as well, the destination is a provider"
        );
    }

    #[test]
    fn test_check_provider_tenants_refuses_an_unmapped_provider_with_outbound_oauth() {
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "submitter", "valueIdentifier": {"system": "http://ehr", "value": "ehr-1"}},
                {"name": "submissionId", "valueString": "s1"},
                {"name": "manifestUrl", "valueUrl": "https://provider.example/manifest.json"},
                {"name": "fhirBaseUrl", "valueUrl": "https://provider.example/fhir"},
                {"name": "oauthMetadataUrl", "valueUrl": "https://auth.example/.well-known/smart-configuration?k=secret123"}
            ]
        });
        let req = parse_submit_request(&body).expect("valid");
        let outbound = |bindings: &[&str]| BulkSubmitConfig {
            client_id: Some("hfs".to_string()),
            private_key: Some("pem".to_string()),
            provider_tenants: bindings.iter().map(|s| s.to_string()).collect(),
            ..BulkSubmitConfig::default()
        };
        let refusal = |cfg: &BulkSubmitConfig, tenant: &str| match check_provider_tenants(
            &req, cfg, tenant,
        ) {
            Ok(()) => None,
            Err(RestError::Forbidden { message }) => Some(message),
            Err(other) => panic!("expected a 403, got {other:?}"),
        };

        assert_eq!(
            refusal(&BulkSubmitConfig::default(), "t1"),
            None,
            "without outbound OAuth HFS presents no identity"
        );

        let err = refusal(&outbound(&[]), "t1").expect("no mapping refuses");
        assert!(err.contains("https://auth.example"), "{err}");
        assert!(err.contains("HFS_BULK_SUBMIT_PROVIDER_TENANTS"), "{err}");
        assert!(err.contains("'t1'"), "{err}");
        assert!(!err.contains("secret123"), "{err}");
        assert!(!err.contains("  "), "one sentence, single-spaced: {err}");

        let mapped = outbound(&[
            "https://auth.example=t1|t2",
            "https://provider.example=t1|t2",
        ]);
        assert_eq!(refusal(&mapped, "t1"), None);
        assert_eq!(refusal(&mapped, "t2"), None);
        let err = refusal(&mapped, "t3").expect("another tenant is refused");
        assert!(err.contains("'t3'"), "{err}");

        let elsewhere = outbound(&["https://provider.example=t1"]);
        assert!(
            refusal(&elsewhere, "t1").is_some(),
            "the metadata origin must be mapped"
        );
    }

    #[test]
    fn test_check_provider_tenants_refuses_a_manifest_at_another_tenants_provider() {
        let request = |manifest_url: &str, with_metadata: bool| {
            let mut parameter = vec![
                json!({"name": "submitter", "valueIdentifier": {"system": "http://ehr", "value": "ehr-1"}}),
                json!({"name": "submissionId", "valueString": "s1"}),
                json!({"name": "manifestUrl", "valueUrl": manifest_url}),
                json!({"name": "fhirBaseUrl", "valueUrl": "https://data.example/fhir"}),
            ];
            if with_metadata {
                parameter.push(json!({
                    "name": "oauthMetadataUrl",
                    "valueUrl": "https://auth.example/.well-known/smart-configuration"
                }));
            }
            parse_submit_request(&json!({"resourceType": "Parameters", "parameter": parameter}))
                .expect("valid")
        };
        let cfg = |bindings: &[&str]| BulkSubmitConfig {
            client_id: Some("hfs".to_string()),
            private_key: Some("pem".to_string()),
            provider_tenants: bindings.iter().map(|s| s.to_string()).collect(),
            ..BulkSubmitConfig::default()
        };
        let refusal = |req: &SubmitRequest, cfg: &BulkSubmitConfig, tenant: &str| {
            match check_provider_tenants(req, cfg, tenant) {
                Ok(()) => None,
                Err(RestError::Forbidden { message }) => Some(message),
                Err(other) => panic!("expected a 403, got {other:?}"),
            }
        };

        // One authorization server issues tokens for both tenants' providers;
        // the data of `ty`'s provider is on its own origin.
        let shared = cfg(&["https://auth.example=tx|ty", "https://data.example=ty"]);
        let manifest = request(
            "https://data.example/bulk/manifest.json?sig=secret123",
            true,
        );
        assert_eq!(refusal(&manifest, &shared, "ty"), None);
        let err = refusal(&manifest, &shared, "tx").expect("tx is not mapped to the data origin");
        assert!(err.contains("`manifestUrl`"), "{err}");
        assert!(err.contains("https://data.example"), "{err}");
        assert!(err.contains("'tx'"), "{err}");
        assert!(err.contains("HFS_BULK_SUBMIT_PROVIDER_TENANTS"), "{err}");
        assert!(!err.contains("secret123"), "{err}");

        // Providers that share one origin are told apart by path.
        let by_path = cfg(&[
            "https://auth.example=tx|ty",
            "https://data.example/org-a=tx",
            "https://data.example/org-b=ty",
        ]);
        let org_b = request("https://data.example/org-b/manifest.json", true);
        assert_eq!(refusal(&org_b, &by_path, "ty"), None);
        assert!(refusal(&org_b, &by_path, "tx").is_some());
        let org_a = request("https://data.example/org-a/manifest.json", true);
        assert_eq!(refusal(&org_a, &by_path, "tx"), None);

        // Without an oauthMetadataUrl no token is obtained, so the manifest
        // is fetched anonymously and the mapping does not apply.
        let anonymous = request("https://data.example/bulk/manifest.json", false);
        assert_eq!(refusal(&anonymous, &shared, "tx"), None);
    }

    #[test]
    fn test_fhir_base_url_required_with_manifest() {
        let body = json!({"resourceType": "Parameters", "parameter": [
            param("submitter", "valueIdentifier", json!({"value": "e"})),
            param("submissionId", "valueString", json!("s")),
            param("manifestUrl", "valueUrl", json!("https://p/m.json")),
        ]});
        assert!(parse_submit_request(&body).is_err());
    }

    #[test]
    fn test_submission_status_codes() {
        for code in ["in-progress", "completed", "stopped"] {
            let body = json!({"resourceType": "Parameters", "parameter": [
                param("submitter", "valueIdentifier", json!({"value": "e"})),
                param("submissionId", "valueString", json!("s")),
                param("submissionStatus", "valueCoding", json!({
                    "system": "http://hl7.org/fhir/event-status", "code": code
                })),
            ]});
            let req = parse_submit_request(&body).expect("valid status");
            assert_eq!(req.submission_status, code);
        }
        // Invalid code rejected.
        let body = json!({"resourceType": "Parameters", "parameter": [
            param("submitter", "valueIdentifier", json!({"value": "e"})),
            param("submissionId", "valueString", json!("s")),
            param("submissionStatus", "valueCoding", json!({"code": "bogus"})),
        ]});
        assert!(parse_submit_request(&body).is_err());
    }

    #[test]
    fn test_refuses_a_routing_file_request_header() {
        for name in [
            "Host",
            "range",
            "Proxy-Authorization",
            "X-Forwarded-Host",
            "forwarded",
            "X-Original-URL",
            "X-Rewrite-URL",
            "X-HTTP-Method-Override",
            "X-Real-IP",
        ] {
            let body = json!({"resourceType": "Parameters", "parameter": [
                param("submitter", "valueIdentifier", json!({"value": "e"})),
                param("submissionId", "valueString", json!("s")),
                param("manifestUrl", "valueUrl", json!("https://p/m.json")),
                param("fhirBaseUrl", "valueUrl", json!("https://p/fhir")),
                json!({"name": "fileRequestHeader", "part": [
                    {"name": "headerName", "valueString": name},
                    {"name": "headerValue", "valueString": "other.internal"}
                ]}),
            ]});
            let error = parse_submit_request(&body).expect_err(name);
            assert!(error.to_string().contains(name), "{name}: {error}");
        }
    }

    #[test]
    fn test_parses_structured_parts() {
        let body = json!({"resourceType": "Parameters", "parameter": [
            param("submitter", "valueIdentifier", json!({"value": "e"})),
            param("submissionId", "valueString", json!("s")),
            param("manifestUrl", "valueUrl", json!("https://p/m.json")),
            param("fhirBaseUrl", "valueUrl", json!("https://p/fhir")),
            param("oauthMetadataUrl", "valueUrl", json!("https://p/.well-known/smart-configuration")),
            json!({"name": "fileRequestHeader", "part": [
                {"name": "headerName", "valueString": "X-Custom"},
                {"name": "headerValue", "valueString": "abc"}
            ]}),
            json!({"name": "import", "part": [
                {"name": "parameterUrl", "valueUri": IMPORT_MODE_PARAMETER_URL},
                {"name": "parameterValue", "valueString": "replace"}
            ]}),
            json!({"name": "metadata", "part": [
                {"name": "parameterUrl", "valueUri": "https://ex/ctx"},
                {"name": "parameterValue", "valueString": "v"}
            ]}),
        ]});
        let req = parse_submit_request(&body).expect("valid");
        assert_eq!(
            req.file_request_headers,
            vec![("X-Custom".to_string(), "abc".to_string())]
        );
        assert_eq!(
            req.oauth_metadata_urls,
            vec!["https://p/.well-known/smart-configuration".to_string()]
        );
        assert_eq!(req.import_directives.len(), 1);
        assert_eq!(req.import_directives[0].1, "replace");
        assert_eq!(req.metadata.len(), 1);
    }

    /// Builds a kickoff body carrying a single `import` or `metadata` directive.
    fn body_with_directive(kind: &str, parts: Value) -> Value {
        json!({"resourceType": "Parameters", "parameter": [
            param("submitter", "valueIdentifier", json!({"value": "e"})),
            param("submissionId", "valueString", json!("s")),
            param("manifestUrl", "valueUrl", json!("https://p/m.json")),
            param("fhirBaseUrl", "valueUrl", json!("https://p/fhir")),
            json!({"name": kind, "part": parts}),
        ]})
    }

    #[test]
    fn test_directive_parts_are_required_and_absolute() {
        for kind in ["import", "metadata"] {
            // parameterValue missing (1..1 in the IG).
            let body = body_with_directive(
                kind,
                json!([{"name": "parameterUrl", "valueUri": "https://ex/a"}]),
            );
            assert!(parse_submit_request(&body).is_err(), "{kind} without value");

            // parameterUrl missing.
            let body = body_with_directive(
                kind,
                json!([{"name": "parameterValue", "valueString": "v"}]),
            );
            assert!(parse_submit_request(&body).is_err(), "{kind} without url");

            // parameterUrl SHALL be an absolute URL.
            let body = body_with_directive(
                kind,
                json!([
                    {"name": "parameterUrl", "valueUri": "not-absolute"},
                    {"name": "parameterValue", "valueString": "v"}
                ]),
            );
            assert!(parse_submit_request(&body).is_err(), "{kind} relative url");
        }
    }

    #[test]
    fn test_import_mode_directive_values() {
        for mode in ["replace", "merge"] {
            let body = body_with_directive(
                "import",
                json!([
                    {"name": "parameterUrl", "valueUri": IMPORT_MODE_PARAMETER_URL},
                    {"name": "parameterValue", "valueString": mode}
                ]),
            );
            let req = parse_submit_request(&body).expect("recognized mode");
            // A recognized directive is accepted under both handling postures.
            assert!(validate_import_directives(&req.import_directives, true).is_ok());
            assert!(validate_import_directives(&req.import_directives, false).is_ok());
            assert_eq!(
                ImportMode::from_directives(&req.import_directives),
                ImportMode::parse(mode).unwrap()
            );
        }

        // An unusable value for a directive we DO recognize is always a 400.
        let body = body_with_directive(
            "import",
            json!([
                {"name": "parameterUrl", "valueUri": IMPORT_MODE_PARAMETER_URL},
                {"name": "parameterValue", "valueString": "upsert"}
            ]),
        );
        let req = parse_submit_request(&body).expect("parses");
        assert!(validate_import_directives(&req.import_directives, false).is_err());
        assert!(validate_import_directives(&req.import_directives, true).is_err());
    }

    #[test]
    fn test_unrecognized_import_directive_handling() {
        let body = body_with_directive(
            "import",
            json!([
                {"name": "parameterUrl", "valueUri": "https://ex/unknown-option"},
                {"name": "parameterValue", "valueString": "on"}
            ]),
        );
        let req = parse_submit_request(&body).expect("parses");
        // Lenient (default): ignored, and the mode falls back to replace.
        assert!(validate_import_directives(&req.import_directives, false).is_ok());
        assert_eq!(
            ImportMode::from_directives(&req.import_directives),
            ImportMode::Replace
        );
        // Strict: rejected.
        assert!(validate_import_directives(&req.import_directives, true).is_err());
    }

    #[test]
    fn test_metadata_is_never_rejected_under_strict() {
        // HFS retains every `metadata` part verbatim, so unknown URLs are not a
        // reason to fail the kickoff even under `Prefer: handling=strict`.
        let body = body_with_directive(
            "metadata",
            json!([
                {"name": "parameterUrl", "valueUri": "https://ex/whatever"},
                {"name": "parameterValue", "valueString": "v"}
            ]),
        );
        let req = parse_submit_request(&body).expect("parses");
        assert_eq!(req.metadata.len(), 1);
        assert!(validate_import_directives(&req.import_directives, true).is_ok());
    }

    #[test]
    fn test_submission_status_wrong_system_rejected() {
        let body = json!({"resourceType": "Parameters", "parameter": [
            {"name": "submitter", "valueIdentifier": {"value": "e"}},
            {"name": "submissionId", "valueString": "s"},
            {"name": "submissionStatus", "valueCoding": {
                "system": "http://example.org/wrong", "code": "in-progress"
            }}
        ]});
        assert!(parse_submit_request(&body).is_err());

        // Correct system accepted.
        let body = json!({"resourceType": "Parameters", "parameter": [
            {"name": "submitter", "valueIdentifier": {"value": "e"}},
            {"name": "submissionId", "valueString": "s"},
            {"name": "submissionStatus", "valueCoding": {
                "system": "http://hl7.org/fhir/event-status", "code": "completed"
            }}
        ]});
        assert_eq!(
            parse_submit_request(&body).unwrap().submission_status,
            "completed"
        );
    }

    #[test]
    fn test_neither_status_nor_manifest_rejected() {
        let body = json!({"resourceType": "Parameters", "parameter": [
            {"name": "submitter", "valueIdentifier": {"value": "e"}},
            {"name": "submissionId", "valueString": "s"}
        ]});
        assert!(parse_submit_request(&body).is_err());
    }

    fn principal_with(scope: &str, subject: &str) -> Principal {
        Principal {
            subject: subject.to_string(),
            issuer: "https://issuer".to_string(),
            tenant_id: None,
            scopes: helios_auth::scope::ScopeSet::parse(scope),
            jti: None,
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            custom_claims: serde_json::Map::new(),
            ..Default::default()
        }
    }

    #[test]
    fn test_check_provider_clients_refuses_an_unlisted_client_at_a_restricted_location() {
        let request = |manifest_url: &str, with_metadata: bool| {
            let mut parameter = vec![
                json!({"name": "submitter", "valueIdentifier": {"system": "http://ehr", "value": "ehr-1"}}),
                json!({"name": "submissionId", "valueString": "s1"}),
                json!({"name": "manifestUrl", "valueUrl": manifest_url}),
                json!({"name": "fhirBaseUrl", "valueUrl": "https://ehr.example/fhir"}),
            ];
            if with_metadata {
                parameter.push(json!({
                    "name": "oauthMetadataUrl",
                    "valueUrl": "https://ehr.example/oauth/.well-known/smart-configuration"
                }));
            }
            parse_submit_request(&json!({"resourceType": "Parameters", "parameter": parameter}))
                .expect("valid")
        };
        let cfg = |outbound: bool, clients: &[&str]| BulkSubmitConfig {
            client_id: outbound.then(|| "hfs".to_string()),
            private_key: outbound.then(|| "pem".to_string()),
            provider_tenants: vec!["https://ehr.example=t1".to_string()],
            provider_clients: clients.iter().map(|s| s.to_string()).collect(),
            ..BulkSubmitConfig::default()
        };
        let refusal = |req: &SubmitRequest, cfg: &BulkSubmitConfig, client: Option<&str>| {
            let principal = client.map(|subject| principal_with("system/bulk-submit", subject));
            match check_provider_clients(req, cfg, principal.as_ref()) {
                Ok(()) => None,
                Err(RestError::Forbidden { message }) => Some(message),
                Err(other) => panic!("expected a 403, got {other:?}"),
            }
        };
        let restricted = cfg(true, &["https://ehr.example/org-a=client-a"]);
        let org_a = request(
            "https://ehr.example/org-a/manifest.json?sig=secret123",
            true,
        );
        let org_b = request("https://ehr.example/org-b/manifest.json", true);

        assert_eq!(refusal(&org_a, &restricted, Some("client-a")), None);
        let err = refusal(&org_a, &restricted, Some("client-b")).expect("unlisted client");
        assert!(err.contains("manifestUrl"), "{err}");
        assert!(err.contains("https://ehr.example/org-a"), "{err}");
        assert!(err.contains("'client-b'"), "{err}");
        assert!(err.contains("HFS_BULK_SUBMIT_PROVIDER_CLIENTS"), "{err}");
        assert!(!err.contains("secret123"), "{err}");
        assert!(!err.contains("  "), "one sentence, single-spaced: {err}");
        let err = refusal(&org_a, &restricted, None).expect("no principal matches");
        assert!(err.contains("no authenticated client"), "{err}");

        assert_eq!(
            refusal(&org_b, &restricted, Some("client-b")),
            None,
            "a location not listed is not restricted"
        );
        assert_eq!(refusal(&org_b, &restricted, None), None);

        let metadata_restricted = cfg(true, &["https://ehr.example/oauth=client-a"]);
        let err = refusal(&org_b, &metadata_restricted, Some("client-b"))
            .expect("the metadata location is restricted");
        assert!(err.contains("oauthMetadataUrl"), "{err}");

        assert_eq!(
            refusal(
                &request("https://ehr.example/org-a/m.json", false),
                &restricted,
                Some("client-b")
            ),
            None,
            "without an oauthMetadataUrl HFS presents no identity"
        );
        assert_eq!(
            refusal(
                &org_a,
                &cfg(false, &["https://ehr.example/org-a=client-a"]),
                Some("client-b")
            ),
            None,
            "without outbound OAuth HFS presents no identity"
        );
        assert_eq!(refusal(&org_a, &cfg(true, &[]), Some("client-b")), None);
    }

    #[test]
    fn test_check_submitter_client_binds_submitters_to_clients() {
        let mapped = BulkSubmitConfig {
            submitters: vec![
                "client-a=http://ehr|ehr-1".to_string(),
                "client-b=|lab".to_string(),
            ],
            ..BulkSubmitConfig::default()
        };
        let a = principal_with("system/bulk-submit", "client-a");
        let b = principal_with("system/bulk-submit", "client-b");
        let c = principal_with("system/bulk-submit", "client-c");
        let wildcard = principal_with("system/*.cruds", "operator");
        let refusal =
            |cfg: &BulkSubmitConfig, p: Option<&Principal>, system: Option<&str>, value: &str| {
                match check_submitter_client(cfg, p, system, value) {
                    Ok(()) => None,
                    Err(RestError::Forbidden { message }) => Some(message),
                    Err(other) => panic!("expected a 403, got {other:?}"),
                }
            };

        assert_eq!(
            refusal(&mapped, Some(&a), Some("http://ehr"), "ehr-1"),
            None
        );
        assert_eq!(refusal(&mapped, Some(&b), None, "lab"), None);
        assert_eq!(refusal(&mapped, Some(&b), Some(""), "lab"), None);

        let err = refusal(&mapped, Some(&b), Some("http://ehr"), "ehr-1")
            .expect("a client mapped to another submitter is refused");
        assert!(err.contains("'client-b'"), "{err}");
        assert!(err.contains("http://ehr|ehr-1"), "{err}");
        assert!(err.contains("HFS_BULK_SUBMIT_SUBMITTERS"), "{err}");
        assert!(
            refusal(&mapped, Some(&c), Some("http://ehr"), "ehr-1").is_some(),
            "an unmapped client is refused"
        );
        assert!(
            refusal(&mapped, Some(&wildcard), Some("http://ehr"), "ehr-1").is_some(),
            "a system wildcard is not a mapping"
        );

        let unmapped = BulkSubmitConfig::default();
        assert_eq!(
            refusal(&unmapped, Some(&c), Some("http://ehr"), "ehr-1"),
            None,
            "no mapping binds no submitter"
        );
        assert_eq!(
            refusal(&mapped, None, Some("http://ehr"), "ehr-1"),
            None,
            "authentication disabled"
        );
    }

    #[test]
    fn test_submit_scope_gate() {
        // Auth disabled → allowed.
        assert!(check_submit_scope(None).is_ok());
        // Missing scope → forbidden.
        let p = principal_with("system/Patient.rs", "c1");
        assert!(matches!(
            check_submit_scope(Some(&p)),
            Err(RestError::Forbidden { .. })
        ));
        // Explicit operation scope → allowed.
        let p = principal_with("system/bulk-submit", "c1");
        assert!(check_submit_scope(Some(&p)).is_ok());
        // System wildcard with the create bit → allowed.
        let p = principal_with("system/*.cruds", "c1");
        assert!(check_submit_scope(Some(&p)).is_ok());
        // A read-only system wildcard does not ingest.
        for scopes in ["system/*.rs", "system/*.ruds", "user/*.cruds"] {
            let p = principal_with(scopes, "c1");
            assert!(
                matches!(
                    check_submit_scope(Some(&p)),
                    Err(RestError::Forbidden { .. })
                ),
                "{scopes}"
            );
        }
    }

    fn billed(ip: &str) -> Option<RateLimitPeer> {
        Some(crate::extractors::rate_limit_peer(
            ip.parse().unwrap(),
            &crate::config::ServerConfig::for_testing(),
        ))
    }

    /// The poll limiter keys on a digest of the token: the caller's path
    /// segment, however long, does not size the bucket, and distinct tokens
    /// still get distinct buckets.
    #[test]
    fn poll_rate_limit_key_carries_a_digest_of_the_token_not_the_token() {
        let peer = billed("203.0.113.7");
        let short = poll_rate_limit_key("11111111-1111-4111-8111-111111111111", None, peer).key;
        let long = poll_rate_limit_key(&"x".repeat(60_000), None, peer).key;
        assert_eq!(short.len(), long.len(), "{short} vs {long}");
        assert!(short.len() < 100, "{short}");
        assert!(!long.contains("xxxx"));
        assert_ne!(short, long);
        assert_ne!(
            poll_rate_limit_key("11111111-1111-4111-8111-111111111111", None, peer),
            poll_rate_limit_key("22222222-2222-4222-8222-222222222222", None, peer)
        );
    }

    /// A client that keeps polling tokens which resolve to nothing is refused
    /// once its misses reach the poll limit, before any lookup, whatever token
    /// it invents next; another client is unaffected, and a caller with
    /// neither a principal nor a peer address is never billed (#2680).
    #[test]
    fn invented_poll_tokens_spend_one_budget_per_client() {
        let cfg = BulkSubmitConfig {
            poll_rate_limit: 3,
            poll_rate_window_secs: 60,
            ..BulkSubmitConfig::default()
        };
        let peer = billed("198.51.100.26");
        for i in 0..3 {
            check_poll_miss_ceiling(&cfg, None, peer).expect("misses left");
            assert!(matches!(
                poll_miss(&cfg, None, peer, &format!("made-up-{i}")),
                RestError::NotFound { .. }
            ));
        }
        assert!(matches!(
            check_poll_miss_ceiling(&cfg, None, peer),
            Err(RestError::TooManyRequests {
                retry_after_secs: Some(1..=60),
                ..
            })
        ));

        let other = billed("198.51.100.27");
        check_poll_miss_ceiling(&cfg, None, other).expect("another client has its own budget");

        for i in 0..5 {
            let _ = poll_miss(&cfg, None, None, &format!("anonymous-{i}"));
        }
        check_poll_miss_ceiling(&cfg, None, None).expect("no client identity, no shared bucket");
    }

    /// Misses on the cancel and file routes are charged to the budget a poll
    /// miss spends, and keep the resource type and id of their own route.
    #[test]
    fn cancel_and_file_misses_spend_the_poll_miss_budget() {
        let cfg = BulkSubmitConfig {
            poll_rate_limit: 3,
            poll_rate_window_secs: 60,
            ..BulkSubmitConfig::default()
        };
        let peer = billed("198.51.100.81");

        match token_miss(&cfg, None, peer, "bulk-submit-file", "t-1/part".to_string()) {
            RestError::NotFound { resource_type, id } => {
                assert_eq!(resource_type, "bulk-submit-file");
                assert_eq!(id, "t-1/part");
            }
            other => panic!("expected a 404, got {other:?}"),
        }
        let _ = token_miss(&cfg, None, peer, "bulk-submit-status", "t-2".to_string());
        check_poll_miss_ceiling(&cfg, None, peer).expect("one miss left");
        let _ = poll_miss(&cfg, None, peer, "t-3");
        assert!(matches!(
            check_poll_miss_ceiling(&cfg, None, peer),
            Err(RestError::TooManyRequests {
                retry_after_secs: Some(1..=60),
                ..
            })
        ));

        let off = BulkSubmitConfig {
            poll_rate_limit: 0,
            ..BulkSubmitConfig::default()
        };
        let unbilled = billed("198.51.100.83");
        assert!(!charge_token_miss(&off, None, unbilled));
        assert!(!charge_token_miss(&cfg, None, None));
        assert!(charge_token_miss(&cfg, None, unbilled));
    }

    /// A poll that misses gives back the per-token bucket it opened, so
    /// invented tokens leave nothing in the limiter that serves polls of real
    /// submissions; a token that resolves keeps its bucket (#3082).
    #[test]
    fn a_missed_poll_leaves_no_per_token_bucket() {
        let cfg = BulkSubmitConfig {
            poll_rate_limit: 2,
            poll_rate_window_secs: 60,
            ..BulkSubmitConfig::default()
        };
        let peer = billed("198.51.100.82");
        let invented = "3082-invented-token";
        let key = poll_rate_limit_key(invented, None, peer).key;

        check_poll_rate_limit(&cfg, invented, None, peer).expect("first poll");
        assert!(POLL_LIMITER.contains(&key));
        assert!(matches!(
            poll_miss(&cfg, None, peer, invented),
            RestError::NotFound { .. }
        ));
        assert!(!POLL_LIMITER.contains(&key));

        let resolved = "3082-resolved-token";
        let resolved_key = poll_rate_limit_key(resolved, None, peer).key;
        for _ in 0..2 {
            check_poll_rate_limit(&cfg, resolved, None, peer).expect("within the limit");
        }
        assert!(POLL_LIMITER.contains(&resolved_key));
        assert!(matches!(
            check_poll_rate_limit(&cfg, resolved, None, peer),
            Err(RestError::TooManyRequests { .. })
        ));
    }

    /// A billed miss gives back its own poll only: the polls of the same token
    /// that were answered for this client stay counted, so mixing misses in
    /// does not raise the per-token limit (#3082).
    #[test]
    fn a_missed_poll_keeps_the_answered_polls_of_its_token() {
        let cfg = BulkSubmitConfig {
            poll_rate_limit: 3,
            poll_rate_window_secs: 60,
            ..BulkSubmitConfig::default()
        };
        let peer = billed("198.51.100.83");
        let token = "3082-mixed-token";
        let key = poll_rate_limit_key(token, None, peer).key;

        for _ in 0..2 {
            check_poll_rate_limit(&cfg, token, None, peer).expect("answered poll");
        }
        // The same token, answered 404 this time (another tenant, say).
        check_poll_rate_limit(&cfg, token, None, peer).expect("admitted before the lookup");
        let _ = poll_miss(&cfg, None, peer, token);
        assert!(POLL_LIMITER.contains(&key));
        check_poll_rate_limit(&cfg, token, None, peer).expect("the one slot the miss gave back");
        assert!(matches!(
            check_poll_rate_limit(&cfg, token, None, peer),
            Err(RestError::TooManyRequests { .. })
        ));
    }

    /// A miss that cannot be billed to a client keeps its per-token bucket, so
    /// a caller with neither a principal nor a peer address stays limited per
    /// token.
    #[test]
    fn an_unbilled_miss_keeps_its_per_token_bucket() {
        let cfg = BulkSubmitConfig {
            poll_rate_limit: 1,
            poll_rate_window_secs: 60,
            ..BulkSubmitConfig::default()
        };
        let invented = "3082-anonymous-token";
        check_poll_rate_limit(&cfg, invented, None, None).expect("first poll");
        let _ = poll_miss(&cfg, None, None, invented);
        assert!(POLL_LIMITER.contains(&poll_rate_limit_key(invented, None, None).key));
        assert!(matches!(
            check_poll_rate_limit(&cfg, invented, None, None),
            Err(RestError::TooManyRequests { .. })
        ));
    }

    /// An anonymous IPv6 client that takes a new /64 per request spends the
    /// budget of the wider network: for misses across tokens, and for polls of
    /// one token.
    #[test]
    fn polls_from_rotating_ipv6_networks_spend_the_wider_budget() {
        let cfg = BulkSubmitConfig {
            poll_rate_limit: 2,
            poll_rate_window_secs: 60,
            ..BulkSubmitConfig::default()
        };
        let server = crate::config::ServerConfig {
            rate_limit_ipv6_wide_factor: 3,
            ..crate::config::ServerConfig::for_testing()
        };
        let from = |ip: String| {
            Some(crate::extractors::rate_limit_peer(
                ip.parse().unwrap(),
                &server,
            ))
        };

        for i in 1..=6 {
            let peer = from(format!("2001:db8:3092:{i:x}::1"));
            check_poll_miss_ceiling(&cfg, None, peer).expect("misses left");
            let _ = poll_miss(&cfg, None, peer, &format!("3092-made-up-{i}"));
        }
        assert!(matches!(
            check_poll_miss_ceiling(&cfg, None, from("2001:db8:3092:ff::1".to_string())),
            Err(RestError::TooManyRequests { .. })
        ));
        check_poll_miss_ceiling(&cfg, None, from("2001:db8:3093:1::1".to_string()))
            .expect("another /48 has its own budget");

        let token = "3092-one-token";
        for i in 1..=6 {
            let peer = from(format!("2001:db8:3094:{i:x}::1"));
            check_poll_rate_limit(&cfg, token, None, peer).expect("within the wider limit");
        }
        let next = from("2001:db8:3094:ff::1".to_string());
        assert!(matches!(
            check_poll_rate_limit(&cfg, token, None, next),
            Err(RestError::TooManyRequests { .. })
        ));
        check_poll_rate_limit(&cfg, "3092-other-token", None, next)
            .expect("the limit is per token");
    }

    #[test]
    fn test_ownership_check() {
        use SmartPermissions as P;
        // Auth disabled → owned.
        assert!(owns_submission(None, Some("owner"), P::READ));
        // Matching subject → owned, whatever the surface.
        let p = principal_with("system/bulk-submit", "owner");
        assert!(owns_submission(Some(&p), Some("owner"), P::READ));
        assert!(owns_submission(Some(&p), Some("owner"), P::DELETE));
        // A system wildcard bypasses ownership for the surfaces its bits cover.
        let p = principal_with("system/*.rs", "someone-else");
        assert!(owns_submission(Some(&p), Some("owner"), P::READ));
        assert!(!owns_submission(Some(&p), Some("owner"), P::DELETE));
        let p = principal_with("system/*.cruds", "someone-else");
        assert!(owns_submission(Some(&p), Some("owner"), P::DELETE));
        // Mismatched subject without wildcard → not owned.
        let p = principal_with("system/bulk-submit", "someone-else");
        assert!(!owns_submission(Some(&p), Some("owner"), P::READ));
        // A user-context wildcard is not a system scope.
        let p = principal_with("user/*.cruds", "someone-else");
        assert!(!owns_submission(Some(&p), Some("owner"), P::READ));
    }

    #[test]
    fn test_parse_page_param() {
        // Absent / empty query → first page.
        assert_eq!(parse_page_param(None).unwrap(), 1);
        assert_eq!(parse_page_param(Some("")).unwrap(), 1);
        // Explicit page, alone or alongside other params.
        assert_eq!(parse_page_param(Some("page=3")).unwrap(), 3);
        assert_eq!(parse_page_param(Some("foo=bar&page=2")).unwrap(), 2);
        // Non-numeric, zero, and negative pages are rejected.
        for q in ["page=abc", "page=0", "page=-1", "page="] {
            assert!(
                matches!(parse_page_param(Some(q)), Err(RestError::BadRequest { .. })),
                "expected 400 for query '{q}'"
            );
        }
    }
}

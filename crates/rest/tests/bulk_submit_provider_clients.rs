//! `HFS_BULK_SUBMIT_PROVIDER_CLIENTS` restricts Data Provider locations to
//! listed clients (#3249). With outbound OAuth configured, a `$bulk-submit`
//! kick-off that names an `oauthMetadataUrl` is refused with `403`, before
//! anything is stored, when that URL or the `manifestUrl` is at a restricted
//! location that does not list the caller's client (token `sub`). The worker
//! checks again, against the owner recorded on the submission, before it
//! obtains or attaches a token. A location no entry lists is not restricted.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::{HeaderName, HeaderValue, StatusCode, header};
use axum::{
    Json, Router,
    routing::{get, post},
};
use axum_test::TestServer;
use helios_audit::ExclusionFilter;
use helios_auth::{AuthConfig, AuthError, AuthProvider, Principal, ScopeSet};
use helios_persistence::backends::local_fs::LocalFsOutputStore;
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_persistence::core::{
    BulkSubmitJobStore, BulkSubmitProvider, DefaultSubmitWorker, ExportOutputStore, FileTokenError,
    FileTokenProvider, ManifestStatus, SubmissionId, SubmitClaimStrategy, SubmitInputFetcher,
    WorkerId,
};
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_rest::bulk_export_auth::BearerScopeAuth;
use helios_rest::bulk_submit_fetcher::HttpSubmitInputFetcher;
use helios_rest::bulk_submit_oauth::{
    JwtClientCredentialsTokenProvider, ProviderClients, ProviderTenants, TrustedProviders,
};
use helios_rest::config::BulkSubmitConfig;
use helios_rest::{AuthMiddlewareState, ServerConfig};
use serde_json::{Value, json};

// Test-only PKCS#8 P-384 private key (ES384), the one
// `bulk_submit_provider_destinations.rs` uses. It protects nothing.
const TEST_ES384_PKCS8: &str = "-----BEGIN PRIVATE KEY-----
MIG2AgEAMBAGByqGSM49AgEGBSuBBAAiBIGeMIGbAgEBBDDh4/zIrHrW0+fKypcL
B1a8x4n3Dvci3RzRNgH6YJqqmtBwLd3Irnx9daxwlD/5U7ahZANiAAQKn/bdkrzR
KkRi8EMcS3BFQ2HtRQlxzLdjZjos4eQkZZUpoZt3tOWMUR4rWAvE8g9Rh5Ro9UUE
JR3ki5aX+jyNPExMQbJF0j0KlaKh5y8MEV6vq8GaqVmsrabIn7CeLUA=
-----END PRIVATE KEY-----
";

/// The tenant of every request in these tests (`ServerConfig::for_testing`).
const TENANT: &str = "test-tenant";

/// `system/bulk-submit`, subject `sub-provider-a`.
const PROVIDER_A: &str = "provider-a-token";
/// `system/bulk-submit`, subject `sub-provider-b`: another client of the
/// same tenant.
const PROVIDER_B: &str = "provider-b-token";

struct StubProvider;

#[async_trait]
impl AuthProvider for StubProvider {
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        let token = authorization_header
            .strip_prefix("Bearer ")
            .ok_or(AuthError::InvalidSignature)?;
        if !matches!(token, PROVIDER_A | PROVIDER_B) {
            return Err(AuthError::InvalidSignature);
        }
        Ok(Principal {
            subject: format!("sub-{}", token.trim_end_matches("-token")),
            issuer: "https://idp.example.com".to_string(),
            scopes: ScopeSet::parse("system/bulk-submit"),
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
            ..Default::default()
        })
    }

    fn name(&self) -> &str {
        "stub"
    }
}

/// A Data Provider on one origin: its authorization server under `/oauth`
/// and its data under `/org-a`. Counts the token requests and the manifest
/// requests it answers, and records the path of every request. Under
/// `/org-b`, a manifest lists a file under `/org-a` spelled with a
/// percent-encoded letter, which a server that decodes paths serves as the
/// `/org-a` file.
struct MockProvider {
    base: String,
    token_hits: Arc<AtomicUsize>,
    manifest_hits: Arc<AtomicUsize>,
    paths: Arc<Mutex<Vec<String>>>,
}

impl MockProvider {
    async fn spawn() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let token_hits = Arc::new(AtomicUsize::new(0));
        let manifest_hits = Arc::new(AtomicUsize::new(0));
        let metadata = json!({ "token_endpoint": format!("{base}/oauth/token") });
        let manifest = json!({
            "transactionTime": "2026-01-01T00:00:00Z",
            "request": format!("{base}/org-a/$export"),
            "requiresAccessToken": true,
            "output": [{"type": "Patient", "url": format!("{base}/org-a/Patient.ndjson")}],
            "error": []
        });
        let org_b_manifest = json!({
            "transactionTime": "2026-01-01T00:00:00Z",
            "request": format!("{base}/org-b/$export"),
            "requiresAccessToken": true,
            "output": [{"type": "Patient", "url": format!("{base}/org-%61/Patient.ndjson")}],
            "error": []
        });
        let paths = Arc::new(Mutex::new(Vec::new()));
        let recorded = paths.clone();
        let app = Router::new()
            .route(
                "/org-b/manifest.json",
                get(move || {
                    let manifest = org_b_manifest.clone();
                    async move { Json(manifest) }
                }),
            )
            .route(
                "/oauth/.well-known/smart-configuration",
                get(move || {
                    let metadata = metadata.clone();
                    async move { Json(metadata) }
                }),
            )
            .route(
                "/oauth/token",
                post({
                    let hits = token_hits.clone();
                    move || {
                        hits.fetch_add(1, Ordering::SeqCst);
                        async move { Json(json!({ "access_token": "tok", "expires_in": 300 })) }
                    }
                }),
            )
            .route(
                "/org-a/manifest.json",
                get({
                    let hits = manifest_hits.clone();
                    move || {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let manifest = manifest.clone();
                        async move { Json(manifest) }
                    }
                }),
            )
            .route(
                "/org-a/Patient.ndjson",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "application/fhir+ndjson")],
                        "{\"resourceType\":\"Patient\",\"id\":\"org-a-p1\"}\n",
                    )
                }),
            )
            .layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    recorded
                        .lock()
                        .unwrap()
                        .push(request.uri().path().to_string());
                    next.run(request)
                },
            ));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            base,
            token_hits,
            manifest_hits,
            paths,
        }
    }

    /// The paths requested under `/org-a`, however they were spelled.
    fn org_a_requests(&self) -> Vec<String> {
        self.paths
            .lock()
            .unwrap()
            .iter()
            .filter(|path| {
                let path = path.to_ascii_lowercase();
                path.starts_with("/org-a") || path.starts_with("/org-%61")
            })
            .cloned()
            .collect()
    }

    fn metadata_url(&self) -> String {
        format!("{}/oauth/.well-known/smart-configuration", self.base)
    }

    /// `HFS_BULK_SUBMIT_PROVIDER_TENANTS`: the whole origin, for the tenant.
    fn tenants(&self) -> Vec<String> {
        vec![format!("{}={TENANT}", self.base)]
    }

    /// `HFS_BULK_SUBMIT_PROVIDER_CLIENTS`: `/org-a` for `clients`.
    fn org_a_for(&self, clients: &str) -> Vec<String> {
        vec![format!("{}/org-a={clients}", self.base)]
    }
}

const AUTHORIZATION: HeaderName = HeaderName::from_static("authorization");

fn bearer(token: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("Bearer {token}")).unwrap()
}

struct Harness {
    server: TestServer,
    backend: Arc<SqliteBackend>,
    output: Arc<LocalFsOutputStore>,
    _tmp: tempfile::TempDir,
}

/// The token source and fetcher the worker uses, with the given client
/// restrictions.
fn fetcher(provider: &MockProvider, provider_clients: &[String]) -> Arc<HttpSubmitInputFetcher> {
    let tokens = JwtClientCredentialsTokenProvider::new_with_trusted_providers(
        "hfs-client",
        TEST_ES384_PKCS8,
        "ES384",
        TrustedProviders::default().allowing_private_networks(true),
        ProviderTenants::parse(provider.tenants()).expect("tenants parse"),
        ProviderClients::parse(provider_clients).expect("clients parse"),
    )
    .expect("parse ES384 key");
    Arc::new(
        HttpSubmitInputFetcher::new(
            Some(tokens as Arc<dyn FileTokenProvider>),
            "system/*.rs".to_string(),
        )
        .with_trusted_providers(TrustedProviders::default().allowing_private_networks(true)),
    )
}

fn harness(provider: &MockProvider, provider_clients: Vec<String>) -> Harness {
    let backend = Arc::new(
        SqliteBackend::with_config(
            ":memory:",
            SqliteBackendConfig {
                data_dir: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
                ..Default::default()
            },
        )
        .expect("in-memory sqlite"),
    );
    backend.init_schema().expect("init schema");
    let tmp = tempfile::tempdir().expect("tempdir");
    let output = Arc::new(LocalFsOutputStore::new(
        tmp.path(),
        "https://wrong-internal.example",
    ));
    let mut config = ServerConfig::for_testing();
    config.bulk_submit = BulkSubmitConfig {
        client_id: Some("hfs-client".to_string()),
        private_key: Some(TEST_ES384_PKCS8.to_string()),
        allow_private_networks: true,
        provider_tenants: provider.tenants(),
        provider_clients: provider_clients.clone(),
        ..BulkSubmitConfig::default()
    };
    let state = helios_rest::AppState::new(Arc::clone(&backend), config).with_bulk_submit(
        backend.clone() as Arc<dyn BulkSubmitJobStore>,
        fetcher(provider, &provider_clients) as Arc<dyn SubmitInputFetcher>,
        output.clone() as Arc<dyn ExportOutputStore>,
        Arc::new(BearerScopeAuth),
    );
    let routes = helios_rest::routing::fhir_routes::create_routes(state);
    let auth = Arc::new(AuthMiddlewareState {
        provider: Arc::new(StubProvider),
        config: Arc::new(AuthConfig::default()),
        audit_sink: Arc::new(helios_audit::sinks::NullSink),
        audit_source_observer: "Device/test".to_string(),
        audit_exclusion_filter: ExclusionFilter::new(vec![]),
        tenant_url_routing: false,
        sessions: None,
        public_base_url: "http://localhost:8080".to_string(),
        trusted_proxies: Default::default(),
    });
    let app = routes
        .layer(axum::middleware::from_fn_with_state(
            auth.clone(),
            helios_rest::middleware::auth::authz_middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            auth,
            helios_rest::middleware::auth::auth_middleware,
        ));
    Harness {
        server: TestServer::new(app).expect("test server"),
        backend,
        output,
        _tmp: tmp,
    }
}

fn tenant() -> TenantContext {
    TenantContext::new(TenantId::new(TENANT), TenantPermissions::full_access())
}

fn submission(submission_id: &str) -> SubmissionId {
    SubmissionId::new("http://ehr|ehr-1".to_string(), submission_id.to_string())
}

async fn kickoff(
    harness: &Harness,
    provider: &MockProvider,
    token: &str,
    submission_id: &str,
    data_path: &str,
) -> axum_test::TestResponse {
    let base = &provider.base;
    harness
        .server
        .post("/$bulk-submit")
        .add_header(AUTHORIZATION, bearer(token))
        .json(&json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "submitter", "valueIdentifier": {"system": "http://ehr", "value": "ehr-1"}},
                {"name": "submissionId", "valueString": submission_id},
                {"name": "manifestUrl", "valueUrl": format!("{base}{data_path}/manifest.json")},
                {"name": "fhirBaseUrl", "valueUrl": format!("{base}/fhir")},
                {"name": "oauthMetadataUrl", "valueUrl": provider.metadata_url()}
            ]
        }))
        .await
}

/// Runs every queued manifest with a worker using `fetcher`.
async fn drain(harness: &Harness, fetcher: Arc<HttpSubmitInputFetcher>) {
    let worker_id = WorkerId::new("provider-clients-worker");
    let worker = DefaultSubmitWorker::new(
        harness.backend.clone(),
        fetcher,
        harness.output.clone(),
        worker_id.clone(),
    );
    while let Some(lease) = harness
        .backend
        .claim_next_manifest(&worker_id, Duration::from_secs(60))
        .await
        .expect("claim_next_manifest")
    {
        worker.run_job(lease).await.expect("run_job");
    }
}

async fn manifest_statuses(harness: &Harness, submission_id: &str) -> Vec<ManifestStatus> {
    harness
        .backend
        .list_manifests(&tenant(), &submission(submission_id))
        .await
        .expect("list manifests")
        .into_iter()
        .map(|manifest| manifest.status)
        .collect()
}

#[tokio::test]
async fn a_listed_client_may_use_a_restricted_provider() {
    let provider = MockProvider::spawn().await;
    let clients = provider.org_a_for("sub-provider-a");
    let harness = harness(&provider, clients.clone());

    let accepted = kickoff(&harness, &provider, PROVIDER_A, "listed-1", "/org-a").await;
    assert_eq!(
        accepted.status_code(),
        StatusCode::OK,
        "{}",
        accepted.text()
    );

    drain(&harness, fetcher(&provider, &clients)).await;
    assert_eq!(
        manifest_statuses(&harness, "listed-1").await,
        [ManifestStatus::Completed]
    );
    assert!(provider.token_hits.load(Ordering::SeqCst) >= 1);
    assert_eq!(provider.manifest_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_unlisted_client_is_refused_before_anything_is_stored() {
    let provider = MockProvider::spawn().await;
    let harness = harness(&provider, provider.org_a_for("sub-provider-a"));

    let refused = kickoff(&harness, &provider, PROVIDER_B, "unlisted-1", "/org-a").await;
    assert_eq!(
        refused.status_code(),
        StatusCode::FORBIDDEN,
        "{}",
        refused.text()
    );
    let outcome: Value = refused.json();
    assert_eq!(outcome["resourceType"], "OperationOutcome", "{outcome}");
    let text = outcome.to_string();
    assert!(text.contains("manifestUrl"), "{text}");
    assert!(text.contains(&format!("{}/org-a", provider.base)), "{text}");
    assert!(text.contains("sub-provider-b"), "{text}");
    assert!(text.contains("HFS_BULK_SUBMIT_PROVIDER_CLIENTS"), "{text}");
    assert!(
        !text.contains("sub-provider-a"),
        "the refusal does not reveal who is listed: {text}"
    );

    assert_eq!(
        harness
            .backend
            .get_submission_status(&tenant(), &submission("unlisted-1"))
            .await
            .expect("status read"),
        None,
        "nothing is stored"
    );
    assert_eq!(provider.token_hits.load(Ordering::SeqCst), 0);
    assert_eq!(provider.manifest_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_location_no_entry_lists_is_not_restricted() {
    let provider = MockProvider::spawn().await;
    let harness = harness(&provider, provider.org_a_for("sub-provider-a"));

    let accepted = kickoff(&harness, &provider, PROVIDER_B, "unrestricted-1", "/org-b").await;
    assert_eq!(
        accepted.status_code(),
        StatusCode::OK,
        "{}",
        accepted.text()
    );
}

#[tokio::test]
async fn without_restrictions_any_client_of_the_tenant_may_name_the_provider() {
    let provider = MockProvider::spawn().await;
    let harness = harness(&provider, Vec::new());

    let accepted = kickoff(&harness, &provider, PROVIDER_B, "open-1", "/org-a").await;
    assert_eq!(
        accepted.status_code(),
        StatusCode::OK,
        "{}",
        accepted.text()
    );
}

/// A submission queued while its owner was listed, run by a worker whose
/// restriction no longer lists it (the operator changed the setting, or
/// another instance runs with a different one): the worker obtains no token
/// and fetches nothing, and the manifest fails.
#[tokio::test]
async fn the_worker_refuses_a_queued_submission_whose_owner_is_not_listed() {
    let provider = MockProvider::spawn().await;
    let harness = harness(&provider, provider.org_a_for("sub-provider-a"));

    let accepted = kickoff(&harness, &provider, PROVIDER_A, "queued-1", "/org-a").await;
    assert_eq!(
        accepted.status_code(),
        StatusCode::OK,
        "{}",
        accepted.text()
    );

    drain(
        &harness,
        fetcher(&provider, &provider.org_a_for("sub-provider-b")),
    )
    .await;
    assert_eq!(
        manifest_statuses(&harness, "queued-1").await,
        [ManifestStatus::Failed]
    );
    assert_eq!(
        provider.token_hits.load(Ordering::SeqCst),
        0,
        "no client assertion is spent for an unlisted owner"
    );
    assert_eq!(
        provider.manifest_hits.load(Ordering::SeqCst),
        0,
        "the manifest is not fetched"
    );
}

/// The worker's token source names the restricted location and the owner,
/// and refuses a submission with no recorded owner.
#[tokio::test]
async fn the_token_source_refuses_an_unlisted_or_missing_owner() {
    let provider = MockProvider::spawn().await;
    let tokens = JwtClientCredentialsTokenProvider::new_with_trusted_providers(
        "hfs-client",
        TEST_ES384_PKCS8,
        "ES384",
        TrustedProviders::default().allowing_private_networks(true),
        ProviderTenants::parse(provider.tenants()).expect("tenants parse"),
        ProviderClients::parse(provider.org_a_for("sub-provider-a")).expect("clients parse"),
    )
    .expect("parse ES384 key");
    let discovery = vec![provider.metadata_url()];
    let destination = format!("{}/org-a/manifest.json", provider.base);
    let location = format!("{}/org-a", provider.base);
    let tenant = TenantId::new(TENANT);

    for owner in [Some("sub-provider-b"), None] {
        let err = tokens
            .token(&tenant, owner, &discovery, "system/*.rs", &destination)
            .await
            .unwrap_err();
        assert_eq!(
            err,
            FileTokenError::UnboundClient {
                location: location.clone(),
                client: owner.map(str::to_string),
            }
        );
        assert!(
            err.to_string().contains("HFS_BULK_SUBMIT_PROVIDER_CLIENTS"),
            "{err}"
        );
    }
    assert_eq!(provider.token_hits.load(Ordering::SeqCst), 0);

    let token = tokens
        .token(
            &tenant,
            Some("sub-provider-a"),
            &discovery,
            "system/*.rs",
            &destination,
        )
        .await;
    assert_eq!(token.as_deref(), Ok("tok"));

    let unrestricted = tokens
        .token(
            &tenant,
            Some("sub-provider-b"),
            &discovery,
            "system/*.rs",
            &format!("{}/org-b/manifest.json", provider.base),
        )
        .await;
    assert_eq!(unrestricted.as_deref(), Ok("tok"));
}

/// A `manifestUrl` under the restricted `/org-a`, spelled so that it does
/// not start with `/org-a` as written but a lenient server (one that
/// decodes percent-encoding, merges slashes, ignores case or strips `;`
/// parameters) serves it from `/org-a`, is refused at the kick-off like the
/// plain spelling. The tenant mapping covers the whole origin, so the client
/// list alone decides.
#[tokio::test]
async fn an_unlisted_client_is_refused_for_every_spelling_of_a_restricted_path() {
    let provider = MockProvider::spawn().await;
    let harness = harness(&provider, provider.org_a_for("sub-provider-a"));

    for (i, data_path) in [
        "/org-%61",
        "/org%2Da",
        "//org-a",
        "/ORG-A",
        "/Org-A/",
        "/org-a;v=1",
        "/org-b%2F..%2Forg-a",
        "/org-b%252F..%252Forg-a",
        "/x/%2e%2e/org-a",
    ]
    .into_iter()
    .enumerate()
    {
        let refused = kickoff(
            &harness,
            &provider,
            PROVIDER_B,
            &format!("spelled-{i}"),
            data_path,
        )
        .await;
        assert_eq!(
            refused.status_code(),
            StatusCode::FORBIDDEN,
            "{data_path}: {}",
            refused.text()
        );
        assert!(
            refused.text().contains("HFS_BULK_SUBMIT_PROVIDER_CLIENTS"),
            "{data_path}: {}",
            refused.text()
        );
    }
    assert_eq!(provider.token_hits.load(Ordering::SeqCst), 0);
    assert_eq!(provider.manifest_hits.load(Ordering::SeqCst), 0);
    assert!(
        provider.org_a_requests().is_empty(),
        "{:?}",
        provider.org_a_requests()
    );

    let listed = kickoff(
        &harness,
        &provider,
        PROVIDER_A,
        "spelled-listed",
        "/org-%61",
    )
    .await;
    assert_eq!(listed.status_code(), StatusCode::OK, "{}", listed.text());
}

/// An unlisted client's own manifest, at an unrestricted location, that
/// lists a file under the restricted `/org-a` with one letter
/// percent-encoded: the worker obtains no token for that file and does not
/// request it, and the manifest fails.
#[tokio::test]
async fn the_worker_refuses_a_file_at_a_restricted_path_spelled_another_way() {
    let provider = MockProvider::spawn().await;
    let clients = provider.org_a_for("sub-provider-a");
    let harness = harness(&provider, clients.clone());

    let accepted = kickoff(&harness, &provider, PROVIDER_B, "own-manifest", "/org-b").await;
    assert_eq!(
        accepted.status_code(),
        StatusCode::OK,
        "{}",
        accepted.text()
    );

    drain(&harness, fetcher(&provider, &clients)).await;
    assert_eq!(
        manifest_statuses(&harness, "own-manifest").await,
        [ManifestStatus::Failed]
    );
    assert!(
        provider.org_a_requests().is_empty(),
        "nothing under /org-a is requested: {:?}",
        provider.org_a_requests()
    );
}

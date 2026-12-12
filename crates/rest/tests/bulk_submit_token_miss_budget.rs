//! The three routes that take a `$bulk-submit` poll token (status poll,
//! cancel, artifact download) spend one budget of `404`s per client: once it
//! is spent, each of them answers `429` with `Retry-After` instead of
//! resolving the token, whether the token is invented or real.
//!
//! Driven through the real router and a SQLite job store, with a peer address
//! on every request, as `axum::serve` with connect info records it.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::ConnectInfo;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::{TestResponse, TestServer};
use helios_persistence::backends::local_fs::LocalFsOutputStore;
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_persistence::core::{
    BulkSubmitJobStore, ExportOutputStore, RemoteManifest, SubmitInputFetcher,
};
use helios_persistence::error::StorageResult;
use helios_rest::ServerConfig;
use helios_rest::bulk_export_auth::BearerScopeAuth;
use helios_rest::config::BulkSubmitConfig;
use serde_json::{Value, json};

/// Names the peer address a request is served from. The limiter is
/// process-global and bills an anonymous caller by peer, so each test uses
/// addresses of its own.
const PEER: HeaderName = HeaderName::from_static("x-test-peer");

const MISS_LIMIT: u32 = 3;

/// No worker runs in these tests; the fetcher is never reached.
struct NoFetcher;

#[async_trait]
impl SubmitInputFetcher for NoFetcher {
    async fn fetch_manifest(
        &self,
        _tenant: &helios_persistence::TenantId,
        _owner: Option<&str>,
        _url: &str,
        _headers: &[(String, String)],
        _oauth: &[String],
        _encryption_key: Option<&Value>,
    ) -> StorageResult<RemoteManifest> {
        unimplemented!("no fetcher in this test")
    }

    async fn open_file_stream(
        &self,
        _tenant: &helios_persistence::TenantId,
        _owner: Option<&str>,
        _url: &str,
        _headers: &[(String, String)],
        _requires_access_token: bool,
        _oauth: &[String],
        _encryption_key: Option<&Value>,
    ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)> {
        unimplemented!("no fetcher in this test")
    }
}

fn server(poll_rate_limit: u32) -> (TestServer, tempfile::TempDir) {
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
    let config = ServerConfig {
        bulk_submit: BulkSubmitConfig {
            poll_rate_limit,
            poll_rate_window_secs: 60,
            ..BulkSubmitConfig::default()
        },
        ..ServerConfig::for_testing()
    };
    let state = helios_rest::AppState::new(Arc::clone(&backend), config).with_bulk_submit(
        backend as Arc<dyn BulkSubmitJobStore>,
        Arc::new(NoFetcher) as Arc<dyn SubmitInputFetcher>,
        output as Arc<dyn ExportOutputStore>,
        Arc::new(BearerScopeAuth),
    );
    let routes =
        helios_rest::routing::fhir_routes::create_routes(state).layer(axum::middleware::from_fn(
            |mut request: axum::extract::Request, next: axum::middleware::Next| async move {
                let peer: IpAddr = request.headers()[&PEER].to_str().unwrap().parse().unwrap();
                request
                    .extensions_mut()
                    .insert(ConnectInfo(SocketAddr::new(peer, 4321)));
                next.run(request).await
            },
        ));
    (TestServer::new(routes).expect("test server"), tmp)
}

async fn poll(server: &TestServer, peer: &'static str, token: &str) -> TestResponse {
    server
        .get(&format!("/bulk-submit-status/{token}"))
        .add_header(PEER, HeaderValue::from_static(peer))
        .await
}

async fn cancel(server: &TestServer, peer: &str, token: &str) -> TestResponse {
    server
        .delete(&format!("/bulk-submit-status/{token}"))
        .add_header(PEER, HeaderValue::from_str(peer).unwrap())
        .await
}

async fn file(server: &TestServer, peer: &str, token: &str, part: &str) -> TestResponse {
    server
        .get(&format!("/bulk-submit-file/{token}/{part}"))
        .add_header(PEER, HeaderValue::from_str(peer).unwrap())
        .await
}

fn identity() -> Vec<Value> {
    vec![
        json!({"name": "submitter", "valueIdentifier": {"system": "http://ehr", "value": "ehr-1"}}),
        json!({"name": "submissionId", "valueString": "it-1"}),
    ]
}

/// Starts a submission from `peer` and returns its poll token.
async fn start_submission(server: &TestServer, peer: &'static str) -> String {
    let mut kickoff = identity();
    kickoff.push(json!({"name": "manifestUrl", "valueUrl": "https://provider/manifest.json"}));
    kickoff.push(json!({"name": "fhirBaseUrl", "valueUrl": "https://provider/fhir"}));
    let created = server
        .post("/$bulk-submit")
        .add_header(PEER, HeaderValue::from_static(peer))
        .json(&json!({"resourceType": "Parameters", "parameter": kickoff}))
        .await;
    assert_eq!(created.status_code(), StatusCode::OK);

    let status = server
        .post("/$bulk-submit-status")
        .add_header(PEER, HeaderValue::from_static(peer))
        .json(&json!({"resourceType": "Parameters", "parameter": identity()}))
        .await;
    assert_eq!(status.status_code(), StatusCode::ACCEPTED);
    status
        .headers()
        .get("content-location")
        .expect("Content-Location")
        .to_str()
        .unwrap()
        .rsplit('/')
        .next()
        .expect("poll token")
        .to_string()
}

fn assert_throttled(response: &TestResponse, what: &str) {
    assert_eq!(
        response.status_code(),
        StatusCode::TOO_MANY_REQUESTS,
        "{what}"
    );
    let secs: u64 = response
        .headers()
        .get("retry-after")
        .unwrap_or_else(|| panic!("{what}: 429 must carry Retry-After"))
        .to_str()
        .unwrap()
        .parse()
        .expect("Retry-After must be delta-seconds");
    assert!((1..=60).contains(&secs), "{what}: Retry-After {secs}");
    let outcome: Value = response.json();
    assert_eq!(outcome["resourceType"], "OperationOutcome", "{what}");
    assert_eq!(outcome["issue"][0]["code"], "throttled", "{what}");
}

/// Invented tokens cost one miss each whichever route they are sent to, and
/// the three routes share the budget: after `MISS_LIMIT` misses spread over
/// them, every route answers `429`. Another client is unaffected.
#[tokio::test]
async fn invented_tokens_spend_one_budget_across_poll_cancel_and_file() {
    let (server, _tmp) = server(MISS_LIMIT);
    let client = "198.51.100.101";

    assert_eq!(
        cancel(&server, client, "invented-1").await.status_code(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        file(&server, client, "invented-2", "x").await.status_code(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        poll(&server, client, "invented-3").await.status_code(),
        StatusCode::NOT_FOUND
    );

    assert_throttled(&cancel(&server, client, "invented-4").await, "cancel");
    assert_throttled(&file(&server, client, "invented-5", "x").await, "file");
    assert_throttled(&poll(&server, client, "invented-6").await, "poll");

    let other = "198.51.100.102";
    assert_eq!(
        cancel(&server, other, "invented-7").await.status_code(),
        StatusCode::NOT_FOUND,
        "another client has its own budget"
    );
    assert_eq!(
        file(&server, other, "invented-8", "x").await.status_code(),
        StatusCode::NOT_FOUND
    );
}

/// The cancel route alone, and the file route alone, each stop at the limit.
#[tokio::test]
async fn each_token_route_stops_at_the_limit_on_its_own() {
    let (server, _tmp) = server(MISS_LIMIT);

    let canceller = "198.51.100.103";
    for i in 0..MISS_LIMIT {
        assert_eq!(
            cancel(&server, canceller, &format!("cancel-{i}"))
                .await
                .status_code(),
            StatusCode::NOT_FOUND
        );
    }
    assert_throttled(&cancel(&server, canceller, "cancel-next").await, "cancel");

    let downloader = "198.51.100.104";
    for i in 0..MISS_LIMIT {
        assert_eq!(
            file(&server, downloader, &format!("file-{i}"), "x")
                .await
                .status_code(),
            StatusCode::NOT_FOUND
        );
    }
    assert_throttled(&file(&server, downloader, "file-next", "x").await, "file");
}

/// A cancel or file miss of an IPv6 client is charged to its /64 and to the
/// /48 around it: the /64 stops at the limit, and the /48 at 16 times the
/// limit however many /64s the misses came from.
#[tokio::test]
async fn an_ipv6_miss_is_charged_to_the_network_and_the_wider_one() {
    let (server, _tmp) = server(1);
    for subnet in 0..16 {
        let client = format!("2001:db8:3081:{subnet:x}::1");
        let missed = if subnet % 2 == 0 {
            cancel(&server, &client, &format!("v6-{subnet}")).await
        } else {
            file(&server, &client, &format!("v6-{subnet}"), "x").await
        };
        assert_eq!(missed.status_code(), StatusCode::NOT_FOUND, "{client}");
        if subnet == 0 {
            assert_throttled(&cancel(&server, &client, "v6-again").await, "same /64");
        }
    }

    let fresh = "2001:db8:3081:ff::1";
    assert_throttled(&cancel(&server, fresh, "v6-fresh").await, "cancel");
    assert_throttled(&file(&server, fresh, "v6-fresh", "x").await, "file");
    assert_eq!(
        cancel(&server, "2001:db8:3082:1::1", "v6-other")
            .await
            .status_code(),
        StatusCode::NOT_FOUND,
        "another /48 has its own budget"
    );
}

/// The budget is checked ahead of the token: a client that has spent it is
/// refused on all three routes even for a token that exists and that it could
/// otherwise use, and the refused cancel leaves the submission in place.
#[tokio::test]
async fn a_spent_budget_refuses_a_real_token_on_every_route() {
    let (server, _tmp) = server(MISS_LIMIT);
    let owner = "198.51.100.105";
    let token = start_submission(&server, owner).await;

    let spender = "198.51.100.106";
    for i in 0..MISS_LIMIT {
        assert_eq!(
            cancel(&server, spender, &format!("spend-{i}"))
                .await
                .status_code(),
            StatusCode::NOT_FOUND
        );
    }

    assert_throttled(&cancel(&server, spender, &token).await, "cancel");
    assert_throttled(&file(&server, spender, &token, "x").await, "file");
    assert_throttled(&poll(&server, spender, &token).await, "poll");

    assert_eq!(
        poll(&server, owner, &token).await.status_code(),
        StatusCode::ACCEPTED,
        "the refused cancel must not have reached the submission"
    );
}

/// An unknown `{part}` of a submission the client may read is a `404` that is
/// not charged: the token resolved, so it is not a miss on the token.
#[tokio::test]
async fn an_unknown_part_of_a_resolved_token_is_not_charged() {
    let (server, _tmp) = server(MISS_LIMIT);
    let client = "198.51.100.107";
    let token = start_submission(&server, client).await;

    for i in 0..MISS_LIMIT + 2 {
        assert_eq!(
            file(&server, client, &token, &format!("no-such-part-{i}"))
                .await
                .status_code(),
            StatusCode::NOT_FOUND,
            "request {i}"
        );
    }

    assert_eq!(
        cancel(&server, client, &token).await.status_code(),
        StatusCode::ACCEPTED,
        "the client's own cancel is served: its budget is untouched"
    );
}

/// `poll_rate_limit = 0` turns the miss budget off on the cancel and file
/// routes as it does on the poll route.
#[tokio::test]
async fn a_limit_of_zero_disables_the_budget_on_cancel_and_file() {
    let (server, _tmp) = server(0);
    let client = "198.51.100.108";
    for i in 0..12 {
        assert_eq!(
            cancel(&server, client, &format!("off-{i}"))
                .await
                .status_code(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            file(&server, client, &format!("off-{i}"), "x")
                .await
                .status_code(),
            StatusCode::NOT_FOUND
        );
    }
}

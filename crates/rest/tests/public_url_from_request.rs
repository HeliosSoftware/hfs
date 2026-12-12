//! `HFS_PUBLIC_URL_FROM_REQUEST`: links in a response follow the address the
//! request came in on, keeping the path of `HFS_BASE_URL` (#3462).

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::ConnectInfo;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::TestServer;
use helios_fhir::FhirVersion;
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_persistence::core::ResourceStorage;
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_rest::ServerConfig;
use helios_rest::config::{MultitenancyConfig, TenantRoutingMode};
use serde_json::{Value, json};

const BASE: &str = "http://hfs.ns.svc.cluster.local:8080/fhir";
/// The proxy listed in `HFS_TRUSTED_PROXIES`, and a client that is not one.
const PROXY: &str = "10.0.0.1";
const CLIENT: &str = "203.0.113.9";

async fn server(public_url_from_request: bool) -> TestServer {
    server_seen_from(public_url_from_request, CLIENT, "").await
}

/// A server whose requests arrive from `peer`, answering to `allowed_hosts`
/// besides the loopback names and the host of [`BASE`].
async fn server_seen_from(
    public_url_from_request: bool,
    peer: &'static str,
    allowed_hosts: &str,
) -> TestServer {
    let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("data"))
        .unwrap_or_else(|| PathBuf::from("data"));
    let backend = SqliteBackend::with_config(
        ":memory:",
        SqliteBackendConfig {
            data_dir: Some(data_dir),
            ..Default::default()
        },
    )
    .expect("SQLite backend");
    backend.init_schema().expect("schema");
    let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
    for id in ["p1", "p2", "p3"] {
        backend
            .create(
                &tenant,
                "Patient",
                json!({ "resourceType": "Patient", "id": id }),
                FhirVersion::R4,
            )
            .await
            .expect("seed Patient");
    }
    let config = ServerConfig {
        multitenancy: MultitenancyConfig {
            routing_mode: TenantRoutingMode::HeaderOnly,
            ..Default::default()
        },
        base_url: BASE.to_string(),
        default_tenant: "t1".to_string(),
        public_url_from_request,
        trusted_proxies: PROXY.parse().expect("proxy list"),
        allowed_hosts: allowed_hosts.to_string(),
        ..ServerConfig::for_testing()
    };
    let state = helios_rest::AppState::new(Arc::new(backend), config);
    let peer: IpAddr = peer.parse().expect("peer address");
    let routes =
        helios_rest::routing::fhir_routes::create_routes(state).layer(axum::middleware::from_fn(
            move |mut request: axum::extract::Request, next: axum::middleware::Next| async move {
                request
                    .extensions_mut()
                    .insert(ConnectInfo(SocketAddr::new(peer, 4321)));
                next.run(request).await
            },
        ));
    TestServer::new(routes).expect("server")
}

fn header(name: &'static str, value: &str) -> (HeaderName, HeaderValue) {
    (
        HeaderName::from_static(name),
        HeaderValue::from_str(value).unwrap(),
    )
}

async fn search_links(server: &TestServer, headers: &[(&'static str, &str)]) -> Vec<String> {
    let mut request = server.get("/Patient").add_query_param("_count", "1");
    for (name, value) in headers {
        let (n, v) = header(name, value);
        request = request.add_header(n, v);
    }
    let response = request.await;
    response.assert_status(StatusCode::OK);
    let body: Value = response.json();
    let mut urls: Vec<String> = body["link"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["url"].as_str().unwrap().to_string())
        .collect();
    urls.extend(
        body["entry"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["fullUrl"].as_str().unwrap().to_string()),
    );
    assert!(urls.len() >= 3, "self, next and one entry: {urls:?}");
    urls
}

fn all_start_with(urls: &[String], base: &str) {
    for url in urls {
        assert!(
            url.starts_with(&format!("{base}/")),
            "{url} is not under {base}"
        );
    }
}

#[tokio::test]
async fn off_by_default_links_use_the_base_url() {
    let server = server(false).await;
    let urls = search_links(&server, &[("host", "localhost:8093")]).await;
    all_start_with(&urls, BASE);
}

#[tokio::test]
async fn on_links_use_the_request_host_and_keep_the_path() {
    let server = server(true).await;
    let urls = search_links(&server, &[("host", "localhost:8093")]).await;
    all_start_with(&urls, "http://localhost:8093/fhir");
}

const FORWARDED: &[(&str, &str)] = &[
    ("host", "localhost:8093"),
    ("x-forwarded-proto", "https"),
    ("x-forwarded-host", "fhir.example.org"),
    ("x-forwarded-port", "8443"),
];

#[tokio::test]
async fn on_links_use_forwarded_headers_from_a_trusted_proxy() {
    let server = server_seen_from(true, PROXY, "fhir.example.org").await;
    let urls = search_links(&server, FORWARDED).await;
    all_start_with(&urls, "https://fhir.example.org:8443/fhir");
}

#[tokio::test]
async fn on_forwarded_headers_from_a_direct_client_are_not_read() {
    let server = server_seen_from(true, CLIENT, "fhir.example.org").await;
    let urls = search_links(&server, FORWARDED).await;
    all_start_with(&urls, "http://localhost:8093/fhir");
}

#[tokio::test]
async fn on_a_host_the_server_does_not_answer_to_falls_back_to_the_base_url() {
    // No name is listed, as on a server bound to every address.
    let server = server(true).await;
    let urls = search_links(&server, &[("host", "evil.test")]).await;
    all_start_with(&urls, BASE);

    // Not through a trusted proxy either.
    let server = server_seen_from(true, PROXY, "fhir.example.org").await;
    let urls = search_links(
        &server,
        &[
            ("host", "localhost:8093"),
            ("x-forwarded-host", "evil.test"),
        ],
    )
    .await;
    all_start_with(&urls, BASE);
}

#[tokio::test]
async fn on_a_listed_host_is_used() {
    let server = server_seen_from(true, CLIENT, "fhir.example.org").await;
    let urls = search_links(&server, &[("host", "fhir.example.org")]).await;
    all_start_with(&urls, "http://fhir.example.org/fhir");
}

#[tokio::test]
async fn on_an_invalid_host_falls_back_to_the_base_url() {
    let server = server_seen_from(true, PROXY, "*").await;
    let urls = search_links(&server, &[("x-forwarded-host", "user@evil.test")]).await;
    all_start_with(&urls, BASE);
}

#[tokio::test]
async fn on_create_location_uses_the_request_host() {
    let server = server(true).await;
    let (n, v) = header("host", "localhost:8093");
    let response = server
        .post("/Patient")
        .add_header(n, v)
        .json(&json!({ "resourceType": "Patient" }))
        .await;
    response.assert_status(StatusCode::CREATED);
    let location = response.headers()["location"].to_str().unwrap().to_string();
    assert!(
        location.starts_with("http://localhost:8093/fhir/Patient/"),
        "{location}"
    );
}

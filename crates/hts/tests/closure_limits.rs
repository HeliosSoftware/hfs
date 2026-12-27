//! How large a hierarchy index (concept closure) one request may build, and
//! what a refused one means for the loads after it.
//!
//! The PostgreSQL half needs Docker:
//!   `cargo test -p helios-hts --features postgres --test closure_limits`

#[cfg(feature = "postgres")]
mod common;

use axum::http::StatusCode;
use serde_json::{Value, json};

fn assert_too_costly((status, body): (StatusCode, Value)) {
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["issue"][0]["code"], "too-costly", "{body}");
}

/// Sends one request to `router`, with `body` as FHIR JSON.
async fn send(
    router: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    use tower::ServiceExt;

    let body = body.map_or_else(String::new, Value::to_string);
    let request = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/fhir+json")
        .body(axum::body::Body::from(body))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await;
    let json = serde_json::from_slice(&bytes.unwrap()).unwrap_or(Value::Null);
    (status, json)
}

/// A code system of one chain, given with `parent` properties because nested
/// concepts would pass the depth a JSON document may have.
fn chain_of(url: &str, codes: usize) -> Value {
    let concept: Vec<Value> = (0..codes)
        .map(|i| match i {
            0 => json!({"code": "c0"}),
            _ => json!({"code": format!("c{i}"), "property": [
                {"code": "parent", "valueCode": format!("c{}", i - 1)}]}),
        })
        .collect();
    json!({"resourceType": "CodeSystem", "id": "long", "url": url, "version": "1",
        "status": "active", "content": "complete", "concept": concept})
}

fn import_of(resources: &[Value]) -> Value {
    let entry: Vec<Value> = resources.iter().map(|r| json!({"resource": r})).collect();
    json!({"resourceType": "Bundle", "type": "collection", "entry": entry})
}

/// The chain of this many concepts takes [`LONG_ROWS`] closure rows, just over
/// the 1,000,000 a REST write may build. One of n concepts takes n(n+1)/2: a
/// concept is its own descendant too.
const LONG: usize = 1414;
const LONG_ROWS: usize = LONG * (LONG + 1) / 2;

/// On a server whose own limit is higher, a REST write of a code system with
/// more than 1,000,000 closure rows is refused and changes nothing.
async fn a_rest_write_builds_at_most_a_million_closure_rows(router: &axum::Router) {
    const URL: &str = "http://closure.example/cs/long";
    let long = chain_of(URL, LONG);
    let subsumes = format!("/CodeSystem/$subsumes?system={URL}&codeA=c0&codeB=c2");

    let refused = send(router, "POST", "/CodeSystem", Some(&long)).await;
    let text = refused.1.to_string();
    assert_too_costly(refused);
    for part in [URL, "more than 1000000 ", "`hts import`"] {
        assert!(text.contains(part), "{part}: {text}");
    }
    let (status, body) = send(router, "GET", "/CodeSystem/long", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = send(router, "GET", &subsumes, None).await;
    assert_ne!(status, StatusCode::OK, "{body}");

    // A refused replacement leaves the closure as it was, and usable.
    let (status, body) = send(router, "PUT", "/CodeSystem/long", Some(&chain_of(URL, 3))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_too_costly(send(router, "PUT", "/CodeSystem/long", Some(&long)).await);
    let members = format!("/ValueSet/$expand?url={URL}?fhir_vs=isa/c0");
    for (uri, pointer, expected) in [
        (&subsumes, "/parameter/0/valueCode", json!("subsumes")),
        (&members, "/expansion/total", json!(3)),
    ] {
        let (status, body) = send(router, "GET", uri, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.pointer(pointer), Some(&expected), "{body}");
    }
    let nothing = import_of(&[]);
    let (status, body) = send(router, "POST", "/import?finalize=true", Some(&nothing)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.get("closures_still_refused").is_none(), "{body}");
}

/// On a server that allows a code system 5 closure rows: one that was refused
/// does not make the finalize of another one a failure, and what a finalize
/// built is counted also when it refuses something.
async fn a_refused_code_system_fails_only_its_own_load(router: axum::Router) {
    const FINALIZE: &str = "/import?finalize=true";
    let url = |name: &str| format!("http://closure.example/cs/{name}");
    let chain = |name: &str, codes: usize| {
        let mut chain = chain_of(&url(name), codes);
        chain["id"] = json!(name);
        chain
    };
    let load = async |uri: &str, resources: &[Value]| {
        send(&router, "POST", uri, Some(&import_of(resources))).await
    };
    // Loaded small and then grown in chunks, so that only a finalize measures
    // the whole hierarchy.
    let small = [chain("large", 2), chain("other", 1), chain("third", 1)];
    let (status, body) = load("/import", &small).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = load(FINALIZE, &[chain("large", 3), chain("other", 2)]).await;
    assert_eq!(status, StatusCode::MULTI_STATUS, "{body}");
    assert_eq!(body["closures_rebuilt"], 1, "{body}");
    let errors = body["errors"].to_string();
    assert!(errors.contains(&url("large|1")), "{errors}");
    assert!(!errors.contains(&url("other")), "{errors}");
    assert!(body.get("closures_still_refused").is_none(), "{body}");

    let (status, body) = load("/import?defer_closure=true", &[chain("third", 2)]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = load(FINALIZE, &[]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["closures_rebuilt"], 1, "{body}");
    assert_eq!(body["closures_still_refused"], json!([url("large|1")]));

    // The same content written again is measured, and refused, again.
    let (status, body) = load(FINALIZE, &[chain("large", 3)]).await;
    assert_eq!(status, StatusCode::MULTI_STATUS, "{body}");
    assert!(body.get("closures_still_refused").is_none(), "{body}");
}

/// A server on its own SQLite file, with the closure limit given or the
/// default one.
#[cfg(feature = "sqlite")]
fn sqlite_router(directory: &tempfile::TempDir, max_closure_rows: Option<usize>) -> axum::Router {
    use helios_hts::{backends::SqliteTerminologyBackend, config::HtsConfig, state::AppState};
    use helios_persistence::backends::sqlite::SqliteBackend;

    let path = directory.path().join("hts.db");
    let store = SqliteBackend::open(&path).unwrap();
    store.init_schema().unwrap();
    let mut backend = SqliteTerminologyBackend::new(path.to_str().unwrap()).unwrap();
    if let Some(rows) = max_closure_rows {
        backend = backend.with_max_closure_rows(rows);
    }
    let state = AppState::new(backend).with_resource_store(store);
    helios_hts::server::create_app(&HtsConfig::default(), state)
}

/// [`sqlite_router`] on a PostgreSQL database of its own.
#[cfg(feature = "postgres")]
async fn postgres_router(max_closure_rows: Option<usize>) -> axum::Router {
    use helios_hts::{backends::PostgresTerminologyBackend, config::HtsConfig, state::AppState};
    use helios_persistence::backends::postgres::PostgresBackend;

    let url = common::TestAppPg::isolated_database_url().await;
    let store = PostgresBackend::from_connection_string(&url).await.unwrap();
    let mut backend = PostgresTerminologyBackend::new(&url).await.unwrap();
    if let Some(rows) = max_closure_rows {
        backend = backend.with_max_closure_rows(rows);
    }
    let state = AppState::new(backend).with_resource_store_pg(store);
    helios_hts::server::create_app(&HtsConfig::default(), state)
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_rest_write_builds_a_smaller_closure_than_an_import_on_sqlite() {
    const URL: &str = "http://closure.example/cs/imported";
    let directory = tempfile::tempdir().unwrap();
    let router = sqlite_router(&directory, None);
    a_rest_write_builds_at_most_a_million_closure_rows(&router).await;

    let bundle = import_of(&[chain_of(URL, LONG)]);
    let (status, body) = send(&router, "POST", "/import", Some(&bundle)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let members = format!("/ValueSet/$expand?url={URL}?fhir_vs=isa/c1400");
    let (status, body) = send(&router, "GET", &members, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let members = body["expansion"]["contains"].to_string();
    assert_eq!(members.matches("\"code\"").count(), 14, "{body}");
}

/// Storing a million rows takes PostgreSQL most of a minute in a debug build,
/// so the import is held to one row less than it needs: the refusal then names
/// the limit it was held to.
#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn a_rest_write_builds_a_smaller_closure_than_an_import_on_postgres() {
    let router = postgres_router(Some(LONG_ROWS - 1)).await;
    a_rest_write_builds_at_most_a_million_closure_rows(&router).await;

    let bundle = import_of(&[chain_of("http://closure.example/cs/imported", LONG)]);
    let refused = send(&router, "POST", "/import", Some(&bundle)).await;
    let text = refused.1.to_string();
    assert_too_costly(refused);
    assert!(
        text.contains(&format!("more than {} ", LONG_ROWS - 1)),
        "{text}"
    );
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_refused_code_system_fails_only_its_own_load_on_sqlite() {
    let directory = tempfile::tempdir().unwrap();
    a_refused_code_system_fails_only_its_own_load(sqlite_router(&directory, Some(5))).await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_code_system_fails_only_its_own_load_on_postgres() {
    a_refused_code_system_fails_only_its_own_load(postgres_router(Some(5)).await).await;
}

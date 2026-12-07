//! Uncached ValueSet expansions on PostgreSQL run in a bounded number of
//! slots, so slow ones cannot occupy the whole connection pool.
//!
//! The test makes expansions slow by holding a lock on `value_set_expansions`
//! from a connection of its own: every uncached `$expand` of a stored
//! ValueSet reads that table first and waits for the lock, with its slot and
//! its pooled connection in hand. `$lookup` does not read the table.
//!
//! Run with:
//!   `cargo test -p helios-hts --features postgres --test postgres_expansion_slots`

#![cfg(feature = "postgres")]

mod common;

use std::time::{Duration, Instant};

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode, header::RETRY_AFTER},
};
use helios_hts::{
    backends::PostgresTerminologyBackend, config::HtsConfig, server::create_app, state::AppState,
};
use helios_persistence::backends::postgres::PostgresBackend;
use serde_json::Value;
use tower::ServiceExt;

const SYSTEM: &str = "http://pg-expansion-slots.example/cs/colours";

/// The slots the backend under test is given.
const SLOTS: usize = 2;

/// How long the backend under test lets an expansion wait for a slot.
const SLOT_WAIT: Duration = Duration::from_millis(200);

fn value_set_url(n: usize) -> String {
    format!("http://pg-expansion-slots.example/vs/colours-{n}")
}

/// One CodeSystem and `SLOTS + 1` stored ValueSets that each include it.
fn bundle() -> String {
    let mut entries = vec![serde_json::json!({"resource": {
        "resourceType": "CodeSystem",
        "url": SYSTEM,
        "version": "1.0.0",
        "status": "active",
        "content": "complete",
        "concept": [
            {"code": "red", "display": "Red"},
            {"code": "green", "display": "Green"}
        ]
    }})];
    for n in 0..=SLOTS {
        entries.push(serde_json::json!({"resource": {
            "resourceType": "ValueSet",
            "url": value_set_url(n),
            "version": "1.0.0",
            "status": "active",
            "compose": {"include": [{"system": SYSTEM}]}
        }}));
    }
    serde_json::json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": entries,
    })
    .to_string()
}

async fn send(router: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
    (status, headers, json)
}

async fn get(router: &Router, path: &str) -> (StatusCode, HeaderMap, Value) {
    let request = Request::builder()
        .method("GET")
        .uri(path)
        .body(Body::empty())
        .unwrap();
    send(router, request).await
}

async fn expand(router: &Router, n: usize) -> (StatusCode, HeaderMap, Value) {
    get(
        router,
        &format!("/ValueSet/$expand?url={}", value_set_url(n)),
    )
    .await
}

async fn lookup(router: &Router, code: &str) -> (StatusCode, HeaderMap, Value) {
    let path = format!("/CodeSystem/$lookup?system={SYSTEM}&code={code}");
    get(router, &path).await
}

/// A database of its own in the shared container, so the table lock below
/// reaches nothing else.
async fn isolated_database_url() -> String {
    let shared = common::pg_http_url().await;
    let db = format!("hts_{}", uuid::Uuid::new_v4().simple());
    let (client, connection) = tokio_postgres::connect(shared, tokio_postgres::NoTls)
        .await
        .expect("connect to create the test database");
    tokio::spawn(connection);
    client
        .batch_execute(&format!("CREATE DATABASE {db}"))
        .await
        .expect("create the test database");
    let (base, _) = shared.rsplit_once('/').expect("database URL has a path");
    format!("{base}/{db}")
}

/// How many statements are waiting for the lock on `value_set_expansions`.
async fn waiting_for_the_lock(locker: &tokio_postgres::Client) -> i64 {
    locker
        .query_one(
            "SELECT count(*) FROM pg_locks l
               JOIN pg_database d ON d.oid = l.database
              WHERE d.datname = current_database()
                AND l.relation = 'value_set_expansions'::regclass
                AND NOT l.granted",
            &[],
        )
        .await
        .expect("count the waiting statements")
        .get(0)
}

#[tokio::test(flavor = "multi_thread")]
async fn expansions_past_the_slots_are_refused_and_other_requests_are_answered() {
    let url = isolated_database_url().await;
    let backend = PostgresTerminologyBackend::new(&url)
        .await
        .expect("terminology backend")
        .with_expansion_slots(SLOTS, SLOT_WAIT);
    let resource_store = PostgresBackend::from_connection_string(&url)
        .await
        .expect("resource store");
    resource_store
        .init_schema()
        .await
        .expect("resource store schema");
    let state = AppState::new(backend).with_resource_store_pg(resource_store);
    let router = create_app(&HtsConfig::default(), state);

    let request = Request::builder()
        .method("POST")
        .uri("/import")
        .header("content-type", "application/fhir+json")
        .body(Body::from(bundle()))
        .unwrap();
    let (status, _, body) = send(&router, request).await;
    assert!(status.is_success(), "import answered {status}: {body}");

    let (locker, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .expect("connect to hold the lock");
    tokio::spawn(connection);
    locker
        .batch_execute("BEGIN; LOCK TABLE value_set_expansions IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("lock value_set_expansions");

    let blocked = futures::future::join_all((0..SLOTS).map(|n| expand(&router, n)));
    tokio::pin!(blocked);

    let probes = async {
        let deadline = Instant::now() + Duration::from_secs(20);
        while waiting_for_the_lock(&locker).await < SLOTS as i64 {
            assert!(
                Instant::now() < deadline,
                "the expansions never reached the locked table"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let looked_up = lookup(&router, "red").await;

        let started = Instant::now();
        let refused = expand(&router, SLOTS).await;
        (looked_up, refused, started.elapsed())
    };

    let (looked_up, refused, refusal_took) = tokio::select! {
        _ = &mut blocked => panic!("the blocked expansions ended while the lock was held"),
        out = probes => out,
    };

    let (status, _, body) = looked_up;
    assert_eq!(status, StatusCode::OK, "lookup under load: {body}");

    let (status, headers, body) = refused;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "expansion past the slots: {body}"
    );
    assert_eq!(body["issue"][0]["code"], "throttled");
    assert_eq!(
        headers
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok()),
        Some("5")
    );
    assert!(
        refusal_took >= SLOT_WAIT,
        "refused after {refusal_took:?}, before the wait for a slot was over"
    );
    assert_eq!(
        waiting_for_the_lock(&locker).await,
        SLOTS as i64,
        "the refused expansion must not reach the database"
    );

    locker
        .batch_execute("COMMIT")
        .await
        .expect("release the lock");

    for (status, _, body) in blocked.await {
        assert_eq!(status, StatusCode::OK, "expansion after the lock: {body}");
    }
    let (status, _, body) = expand(&router, SLOTS).await;
    assert_eq!(status, StatusCode::OK, "expansion with a free slot: {body}");
}

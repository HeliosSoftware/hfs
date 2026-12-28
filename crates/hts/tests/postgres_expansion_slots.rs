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
fn bundle() -> Value {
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

async fn router_over(url: &str, backend: PostgresTerminologyBackend) -> Router {
    let resource_store = PostgresBackend::from_connection_string(url)
        .await
        .expect("resource store");
    resource_store
        .init_schema()
        .await
        .expect("resource store schema");
    let state = AppState::new(backend).with_resource_store_pg(resource_store);
    create_app(&HtsConfig::default(), state)
}

async fn post(router: &Router, path: &str, body: &Value) -> (StatusCode, HeaderMap, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/fhir+json")
        .body(Body::from(body.to_string()))
        .unwrap();
    send(router, request).await
}

#[tokio::test(flavor = "multi_thread")]
async fn expansions_past_the_slots_are_refused_and_other_requests_are_answered() {
    let url = isolated_database_url().await;
    let backend = PostgresTerminologyBackend::new(&url)
        .await
        .expect("terminology backend")
        .with_expansion_slots(SLOTS, SLOT_WAIT);
    let router = router_over(&url, backend).await;
    let (status, _, body) = post(&router, "/import", &bundle()).await;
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

/// More codes than a text filter reads on the thread of the request.
const LARGE: usize = 10_001;

/// A filtered request that waits for a filter slot holds neither an expansion
/// slot nor a connection, however its codes were found: with the only
/// expansion slot in its hands every other expansion would be refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_text_filter_waits_for_its_slot_without_an_expansion_slot() {
    use serde_json::json;

    let url = isolated_database_url().await;
    let backend = PostgresTerminologyBackend::new(&url)
        .await
        .expect("terminology backend")
        .with_expansion_slots(1, SLOT_WAIT)
        // None: every filter over a large set waits, and is then refused.
        .with_filter_slots(0, Duration::from_secs(3));
    let router = router_over(&url, backend).await;

    let mut resources = bundle();
    let concepts: Vec<Value> = (0..LARGE)
        .map(|i| json!({ "code": format!("n{i}"), "display": format!("Number {i}") }))
        .collect();
    let large = "http://pg-expansion-slots.example/cs/numbers";
    let include_large = json!({ "include": [{ "system": large }] });
    for resource in [
        json!({ "resourceType": "CodeSystem", "url": large, "version": "1.0.0",
                "status": "active", "content": "complete", "concept": concepts }),
        json!({ "resourceType": "ValueSet", "url": format!("{large}/vs"),
                "status": "active", "compose": include_large }),
    ] {
        let entries = resources["entry"].as_array_mut().unwrap();
        entries.push(json!({ "resource": resource }));
    }
    let (status, _, body) = post(&router, "/import", &resources).await;
    assert!(status.is_success(), "import answered {status}: {body}");

    let stored = json!({ "name": "url", "valueUri": format!("{large}/vs") });
    let inline = json!({ "name": "valueSet", "resource": {
        "resourceType": "ValueSet", "status": "active", "compose": include_large
    }});
    let pin = json!({ "name": "default-valueset-version",
                      "valueUri": "http://pg-expansion-slots.example/vs/other|1" });
    let tx_resource = json!({ "name": "tx-resource", "resource": {
        "resourceType": "ValueSet", "url": "http://pg-expansion-slots.example/vs/tx",
        "status": "active", "compose": { "include": [{ "system": SYSTEM }] }
    }});
    let request = |extra: Vec<Value>| {
        let mut parameter = vec![
            json!({ "name": "filter", "valueString": "number 1000" }),
            json!({ "name": "count", "valueInteger": 5 }),
        ];
        parameter.extend(extra);
        json!({ "resourceType": "Parameters", "parameter": parameter })
    };

    // The first three put the set in the cache, the last two do not.
    for (n, (case, extra)) in [
        ("stored", vec![stored.clone()]),
        (
            "implicit",
            vec![json!({ "name": "url", "valueUri": format!("{large}?fhir_vs") })],
        ),
        ("inline", vec![inline.clone()]),
        ("version pin", vec![stored.clone(), pin]),
        ("tx-resource", vec![inline.clone(), tx_resource]),
    ]
    .into_iter()
    .enumerate()
    {
        let body = request(extra);
        let filtered = post(&router, "/ValueSet/$expand", &body);
        tokio::pin!(filtered);
        let others = async {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            // A new set each time, which is not in the cache.
            let small = json!({ "resourceType": "Parameters", "parameter": [
                { "name": "valueSet", "resource": {
                    "resourceType": "ValueSet", "status": "active",
                    "compose": { "include": [{ "id": n.to_string(), "system": SYSTEM }] }
                }}
            ]});
            post(&router, "/ValueSet/$expand", &small).await
        };
        let (status, _, body) = tokio::select! {
            (status, _, body) = &mut filtered => panic!("{case}: did not wait: {status} {body}"),
            other = others => other,
        };
        assert_eq!(status, StatusCode::OK, "{case}, other expansion: {body}");

        let (status, headers, body) = filtered.await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{case}: {body}");
        assert!(headers.contains_key(RETRY_AFTER), "{case}");
        let text = body["issue"][0]["diagnostics"].as_str().unwrap();
        assert!(text.contains("text filters"), "{case}: {text}");
    }

    // A tree is built from the database, so it is filtered in the expansion
    // slot that it holds, and does not wait for another one.
    let tree = request(vec![
        stored,
        json!({ "name": "hierarchical", "valueBoolean": true }),
    ]);
    let (status, _, body) = post(&router, "/ValueSet/$expand", &tree).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["expansion"]["total"], 2, "{body}");
    let (status, _, body) = expand(&router, 0).await;
    assert_eq!(status, StatusCode::OK, "the slot is free again: {body}");
}

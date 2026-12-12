//! `HFS_UPDATE_CREATE`: whether a `PUT` may create a resource (#3611).
//!
//! FHIR R5 http.html#update: "Servers MAY choose to allow clients to PUT a
//! resource to a location that does not yet exist on the server - effectively,
//! allowing the client to define the id of the resource", and names the answer
//! of a server that does not: "405 Method Not Allowed - the resource did not
//! exist prior to the update, and the server does not allow client defined
//! ids". `CapabilityStatement.rest.resource.updateCreate` says which.
//!
//! The default allows it for every type, as HFS always has. With it off for a
//! type, every route to the update interaction refuses to create: `PUT
//! [type]/[id]`, a conditional `PUT` whose body names an id, and the `PUT`
//! entries of a batch and of a transaction.

use std::path::PathBuf;
use std::sync::Arc;

use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::{TestResponse, TestServer};
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_rest::config::UpdateCreatePolicy;
use helios_rest::{AppState, ServerConfig};
use serde_json::{Value, json};

const CONTENT_TYPE: HeaderName = HeaderName::from_static("content-type");
const IF_MATCH: HeaderName = HeaderName::from_static("if-match");
const FHIR_JSON: HeaderValue = HeaderValue::from_static("application/fhir+json");

/// An in-memory SQLite server under `policy`, spec search parameters loaded
/// so conditional criteria resolve.
fn server(policy: &str) -> TestServer {
    let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|path| path.parent())
        .map(|path| path.join("data"));
    let backend = SqliteBackend::with_config(
        ":memory:",
        SqliteBackendConfig {
            data_dir,
            ..Default::default()
        },
    )
    .unwrap();
    backend.init_schema().unwrap();
    let state = AppState::new(
        Arc::new(backend),
        ServerConfig {
            update_create: policy.parse::<UpdateCreatePolicy>().unwrap(),
            ..ServerConfig::for_testing()
        },
    );
    TestServer::new(helios_rest::routing::fhir_routes::create_routes(state)).unwrap()
}

async fn put(server: &TestServer, url: &str, body: Value) -> TestResponse {
    server
        .put(url)
        .add_header(CONTENT_TYPE, FHIR_JSON)
        .json(&body)
        .await
}

async fn post(server: &TestServer, url: &str, body: Value) -> TestResponse {
    server
        .post(url)
        .add_header(CONTENT_TYPE, FHIR_JSON)
        .json(&body)
        .await
}

/// Creates a Patient with a server-assigned id and returns the id.
async fn create_patient(server: &TestServer, mrn: &str) -> String {
    let created = post(
        server,
        "/Patient",
        json!({
            "resourceType": "Patient",
            "identifier": [{"system": "urn:example:mrn", "value": mrn}]
        }),
    )
    .await;
    created.assert_status(StatusCode::CREATED);
    created.json::<Value>()["id"].as_str().unwrap().to_string()
}

/// The refusal: `405`, an OperationOutcome coded `not-supported` that names
/// what was addressed.
fn assert_refused(response: &TestResponse, target: &str) {
    response.assert_status(StatusCode::METHOD_NOT_ALLOWED);
    let outcome = response.json::<Value>();
    assert_eq!(outcome["resourceType"], "OperationOutcome");
    assert_eq!(outcome["issue"][0]["code"], "not-supported");
    let text = outcome["issue"][0].to_string();
    assert!(text.contains(target), "{target} not named in {text}");
    assert!(text.contains("update-as-create is disabled"), "{text}");
}

async fn update_create_of(server: &TestServer, resource_type: &str) -> Value {
    let metadata = server.get("/metadata").await;
    metadata.assert_status_ok();
    metadata.json::<Value>()["rest"][0]["resource"]
        .as_array()
        .unwrap()
        .iter()
        .find(|resource| resource["type"] == resource_type)
        .unwrap()["updateCreate"]
        .clone()
}

/// The default is unchanged: a `PUT` to an unknown id creates, and
/// `/metadata` says so.
#[tokio::test]
async fn by_default_a_put_to_an_unknown_id_creates() {
    let server = server("true");
    put(
        &server,
        "/Patient/my-own-id",
        json!({"resourceType": "Patient", "id": "my-own-id"}),
    )
    .await
    .assert_status(StatusCode::CREATED);
    assert_eq!(update_create_of(&server, "Patient").await, true);
}

/// The issue's reproduction with the setting off: `405`, nothing stored, and
/// `/metadata` reports `updateCreate: false`.
#[tokio::test]
async fn disabled_a_put_to_an_unknown_id_is_405_and_stores_nothing() {
    let server = server("false");
    let refused = put(
        &server,
        "/Patient/my-own-id",
        json!({"resourceType": "Patient", "id": "my-own-id", "name": [{"family": "Demo"}]}),
    )
    .await;
    assert_refused(&refused, "Patient/my-own-id");
    server
        .get("/Patient/my-own-id")
        .await
        .assert_status(StatusCode::NOT_FOUND);
    assert_eq!(update_create_of(&server, "Patient").await, false);
}

/// A resource the server created is still updated by `PUT`, and by repeated
/// `PUT`s.
#[tokio::test]
async fn disabled_a_put_to_an_existing_resource_updates_it() {
    let server = server("false");
    let id = create_patient(&server, "upd-1").await;
    for (version, family) in [("2", "First"), ("3", "Second")] {
        let updated = put(
            &server,
            &format!("/Patient/{id}"),
            json!({"resourceType": "Patient", "id": id, "name": [{"family": family}]}),
        )
        .await;
        updated.assert_status_ok();
        let body = updated.json::<Value>();
        assert_eq!(body["meta"]["versionId"], version);
        assert_eq!(body["name"][0]["family"], family);
    }
}

/// A deleted resource has no current version either: a `PUT` does not bring
/// it back, and it stays deleted.
#[tokio::test]
async fn disabled_a_put_does_not_restore_a_deleted_resource() {
    let server = server("false");
    let id = create_patient(&server, "del-1").await;
    server
        .delete(&format!("/Patient/{id}"))
        .await
        .assert_status(StatusCode::NO_CONTENT);

    let refused = put(
        &server,
        &format!("/Patient/{id}"),
        json!({"resourceType": "Patient", "id": id}),
    )
    .await;
    assert_refused(&refused, &format!("Patient/{id}"));
    server
        .get(&format!("/Patient/{id}"))
        .await
        .assert_status(StatusCode::GONE);
}

/// `If-Match` keeps its own answer: with no current version to match it is a
/// failed precondition, `412`, as it is with the setting on.
#[tokio::test]
async fn disabled_if_match_on_an_unknown_id_is_still_412() {
    let server = server("false");
    server
        .put("/Patient/nobody")
        .add_header(CONTENT_TYPE, FHIR_JSON)
        .add_header(IF_MATCH, HeaderValue::from_static("W/\"1\""))
        .json(&json!({"resourceType": "Patient", "id": "nobody"}))
        .await
        .assert_status(StatusCode::PRECONDITION_FAILED);
}

/// A conditional update that matches nothing creates only when the server
/// would assign the id: a body naming an id is an update as create.
#[tokio::test]
async fn disabled_a_conditional_put_creates_only_under_a_server_assigned_id() {
    let server = server("false");

    let refused = put(
        &server,
        "/Patient?identifier=urn:example:mrn|cu-1",
        json!({
            "resourceType": "Patient",
            "id": "chosen-by-client",
            "identifier": [{"system": "urn:example:mrn", "value": "cu-1"}]
        }),
    )
    .await;
    assert_refused(&refused, "Patient?identifier=urn:example:mrn|cu-1");
    server
        .get("/Patient/chosen-by-client")
        .await
        .assert_status(StatusCode::NOT_FOUND);

    let created = put(
        &server,
        "/Patient?identifier=urn:example:mrn|cu-1",
        json!({
            "resourceType": "Patient",
            "identifier": [{"system": "urn:example:mrn", "value": "cu-1"}]
        }),
    )
    .await;
    created.assert_status(StatusCode::CREATED);
    let id = created.json::<Value>()["id"].as_str().unwrap().to_string();
    assert_ne!(id, "chosen-by-client");

    // One match: an update, whether or not the body names the matched id.
    let updated = put(
        &server,
        "/Patient?identifier=urn:example:mrn|cu-1",
        json!({
            "resourceType": "Patient",
            "id": id,
            "active": true,
            "identifier": [{"system": "urn:example:mrn", "value": "cu-1"}]
        }),
    )
    .await;
    updated.assert_status_ok();
    assert_eq!(updated.json::<Value>()["id"], id.as_str());
}

fn bundle(kind: &str, entries: Value) -> Value {
    json!({"resourceType": "Bundle", "type": kind, "entry": entries})
}

/// A batch refuses each creating `PUT` entry on its own and carries on with
/// the rest.
#[tokio::test]
async fn disabled_a_batch_put_entry_is_refused_per_entry() {
    let server = server("false");
    let id = create_patient(&server, "batch-1").await;

    let response = post(
        &server,
        "/",
        bundle(
            "batch",
            json!([
                {
                    "request": {"method": "PUT", "url": "Patient/batch-new"},
                    "resource": {"resourceType": "Patient", "id": "batch-new"}
                },
                {
                    "request": {"method": "PUT", "url": format!("Patient/{id}")},
                    "resource": {"resourceType": "Patient", "id": id, "active": true}
                },
                {
                    "request": {
                        "method": "PUT",
                        "url": "Patient?identifier=urn:example:mrn|batch-none"
                    },
                    "resource": {"resourceType": "Patient", "id": "batch-cond"}
                }
            ]),
        ),
    )
    .await;
    response.assert_status_ok();
    let body = response.json::<Value>();
    let status = |index: usize| body["entry"][index]["response"]["status"].to_string();
    assert!(status(0).contains("405"), "{body}");
    assert_eq!(
        body["entry"][0]["response"]["outcome"]["issue"][0]["code"],
        "not-supported"
    );
    assert!(status(1).contains("200"), "{body}");
    assert!(status(2).contains("405"), "{body}");

    for id in ["batch-new", "batch-cond"] {
        server
            .get(&format!("/Patient/{id}"))
            .await
            .assert_status(StatusCode::NOT_FOUND);
    }
}

/// A transaction with a creating `PUT` entry is refused whole, `405`, and
/// none of its entries is applied.
#[tokio::test]
async fn disabled_a_transaction_with_a_creating_put_rolls_back_as_405() {
    let server = server("false");

    let response = post(
        &server,
        "/",
        bundle(
            "transaction",
            json!([
                {
                    "request": {"method": "POST", "url": "Patient"},
                    "resource": {
                        "resourceType": "Patient",
                        "identifier": [{"system": "urn:example:mrn", "value": "tx-post"}]
                    }
                },
                {
                    "request": {"method": "PUT", "url": "Patient/tx-new"},
                    "resource": {"resourceType": "Patient", "id": "tx-new"}
                }
            ]),
        ),
    )
    .await;
    assert_refused(&response, "Patient/tx-new");
    let text = response.json::<Value>().to_string();
    assert!(text.contains("entry 1"), "client entry index in {text}");

    server
        .get("/Patient/tx-new")
        .await
        .assert_status(StatusCode::NOT_FOUND);
    let search = server
        .get("/Patient?identifier=urn:example:mrn|tx-post")
        .await;
    search.assert_status_ok();
    let found = search.json::<Value>();
    assert!(
        found["entry"].as_array().is_none_or(Vec::is_empty),
        "the POST entry was rolled back: {found}"
    );
}

/// A transaction still updates existing resources through `PUT`, and does not
/// restore a deleted one.
#[tokio::test]
async fn disabled_a_transaction_put_updates_but_does_not_restore() {
    let server = server("false");
    let live = create_patient(&server, "tx-live").await;
    let deleted = create_patient(&server, "tx-deleted").await;
    server
        .delete(&format!("/Patient/{deleted}"))
        .await
        .assert_status(StatusCode::NO_CONTENT);

    let updated = post(
        &server,
        "/",
        bundle(
            "transaction",
            json!([{
                "request": {"method": "PUT", "url": format!("Patient/{live}")},
                "resource": {"resourceType": "Patient", "id": live, "active": true}
            }]),
        ),
    )
    .await;
    updated.assert_status_ok();
    let status = updated.json::<Value>()["entry"][0]["response"]["status"].to_string();
    assert!(status.contains("200"), "{status}");

    let restored = post(
        &server,
        "/",
        bundle(
            "transaction",
            json!([{
                "request": {"method": "PUT", "url": format!("Patient/{deleted}")},
                "resource": {"resourceType": "Patient", "id": deleted}
            }]),
        ),
    )
    .await;
    assert_refused(&restored, &format!("Patient/{deleted}"));
    server
        .get(&format!("/Patient/{deleted}"))
        .await
        .assert_status(StatusCode::GONE);
}

/// A conditional `PUT` entry in a transaction follows the same rule as the
/// conditional update endpoint.
#[tokio::test]
async fn disabled_a_transaction_conditional_put_creates_only_under_a_server_assigned_id() {
    let server = server("false");
    let conditional = |resource: Value| {
        bundle(
            "transaction",
            json!([{
                "request": {
                    "method": "PUT",
                    "url": "Patient?identifier=urn:example:mrn|tx-cu"
                },
                "resource": resource
            }]),
        )
    };

    let refused = post(
        &server,
        "/",
        conditional(json!({
            "resourceType": "Patient",
            "id": "tx-chosen",
            "identifier": [{"system": "urn:example:mrn", "value": "tx-cu"}]
        })),
    )
    .await;
    assert_refused(&refused, "Patient?identifier=urn:example:mrn|tx-cu");
    server
        .get("/Patient/tx-chosen")
        .await
        .assert_status(StatusCode::NOT_FOUND);

    let created = post(
        &server,
        "/",
        conditional(json!({
            "resourceType": "Patient",
            "identifier": [{"system": "urn:example:mrn", "value": "tx-cu"}]
        })),
    )
    .await;
    created.assert_status_ok();
    let status = created.json::<Value>()["entry"][0]["response"]["status"].to_string();
    assert!(status.contains("201"), "{status}");
}

/// `except:` and `only:` set it per resource type, and `/metadata` reports
/// each type's own answer.
#[tokio::test]
async fn the_policy_is_per_resource_type() {
    for policy in ["except:Patient", "only:Organization"] {
        let server = server(policy);

        let refused = put(
            &server,
            "/Patient/p1",
            json!({"resourceType": "Patient", "id": "p1"}),
        )
        .await;
        assert_refused(&refused, "Patient/p1");
        put(
            &server,
            "/Organization/o1",
            json!({"resourceType": "Organization", "id": "o1"}),
        )
        .await
        .assert_status(StatusCode::CREATED);

        assert_eq!(
            update_create_of(&server, "Patient").await,
            false,
            "{policy}"
        );
        assert_eq!(
            update_create_of(&server, "Organization").await,
            true,
            "{policy}"
        );
    }
}

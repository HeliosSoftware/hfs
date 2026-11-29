//! FHIRPath Patch evaluates every `where()` predicate of one patch in one
//! terminology session, so `FHIRPATH_TERMINOLOGY_MAX_CALLS` and the answer
//! cache span all the nodes a path visits (#2966).
//!
//! The predicate contexts take the server and the cap from the environment,
//! which is process-wide: this file holds one test, and sets both before any
//! other thread exists.

#![cfg(feature = "R4")]

use helios_fhir::FhirVersion;
use helios_persistence::core::{PatchError, PatchFormat, apply_patch_for_version};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const VALUE_SET: &str = "http://example.org/fhir/ValueSet/test";
/// A prefix of the stub's own, so a stray request to the port is not counted.
const PREFIX: &str = "/patch-terminology-budget";

fn patient(families: &[&str]) -> Value {
    json!({
        "resourceType": "Patient",
        "id": "p1",
        "name": families.iter().map(|family| json!({"family": family})).collect::<Vec<_>>()
    })
}

fn delete(path: &str) -> PatchFormat {
    PatchFormat::FhirPathPatch(json!({
        "resourceType": "Parameters",
        "parameter": [{"name": "operation", "part": [
            {"name": "type", "valueCode": "delete"},
            {"name": "path", "valueString": path}
        ]}]
    }))
}

#[test]
fn where_predicates_of_one_patch_share_the_terminology_budget_and_cache() {
    // Bind first, so the address is known and the environment is set while
    // this is still the only thread of the process.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let uri = format!("http://{}{PREFIX}", listener.local_addr().unwrap());
    // SAFETY: no other thread exists yet; nothing has been spawned.
    unsafe {
        std::env::set_var("FHIRPATH_TERMINOLOGY_SERVER", &uri);
        std::env::set_var("FHIRPATH_TERMINOLOGY_MAX_CALLS", "2");
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // The stub serves from a thread of its own; the patches below run on this
    // thread, outside any runtime.
    let server = runtime.block_on(async {
        let server = MockServer::builder().listener(listener).start().await;
        Mock::given(method("POST"))
            .and(path(format!("{PREFIX}/ValueSet/$validate-code")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "resourceType": "Parameters",
                "parameter": [{"name": "result", "valueBoolean": true}]
            })))
            .mount(&server)
            .await;
        server
    });

    // Three names, two distinct families: two lookups, the third name is
    // answered from the cache, and the patch stays inside a budget of two.
    let within = apply_patch_for_version(
        &patient(&["a", "a", "b"]),
        &delete(&format!(
            "Patient.name.where(family.memberOf('{VALUE_SET}'))[0]"
        )),
        FhirVersion::R4,
    )
    .expect("three names with two distinct families fit a budget of two");
    assert_eq!(within["name"].as_array().map(Vec::len), Some(2));

    // Four distinct families: the third lookup is refused. Before the session
    // was shared, each name had a budget of its own and all four were sent.
    let over = apply_patch_for_version(
        &patient(&["c", "d", "e", "f"]),
        &delete(&format!(
            "Patient.name.where(family.memberOf('{VALUE_SET}'))[0]"
        )),
        FhirVersion::R4,
    );
    match over {
        Err(PatchError::OperationFailed { ref message, .. }) => {
            assert!(message.contains("Terminology call limit"), "{message}")
        }
        other => panic!("expected the call limit to stop the patch, got {other:?}"),
    }

    let lookups = runtime
        .block_on(server.received_requests())
        .unwrap_or_default()
        .iter()
        .filter(|request| request.url.path().starts_with(PREFIX))
        .count();
    assert_eq!(lookups, 4, "two lookups per patch, not one budget per name");
}

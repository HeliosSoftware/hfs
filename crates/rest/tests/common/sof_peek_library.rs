//! Reusable inline `sql-query` Library peek assertions shared across REST
//! integration suites (PostgreSQL, MongoDB, S3 MinIO, and composites).
//!
//! Each backend suite seeds `n` Patients (`p-0000`..`p-{n-1}`) and `n`
//! Observations (`o-0000`..`o-{n-1}`, referencing `Patient/p-{i:04}`), builds
//! a `TestServer`, and invokes [`assert_inline_library_peek_contract`] (plus
//! [`assert_inline_library_peek_capped_join`] with a small `max_resources`).

#![allow(dead_code)]

use std::collections::HashMap;

use axum::http::{HeaderName, HeaderValue, StatusCode, header};
use axum_test::TestServer;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use helios_fhir::FhirVersion;
use helios_persistence::core::ResourceStorage;
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use serde_json::{Value, json};

const X_TENANT_ID: HeaderName = HeaderName::from_static("x-tenant-id");
const PREFER: HeaderName = HeaderName::from_static("prefer");
const LIB_TYPE_SYSTEM: &str = "https://sql-on-fhir.org/ig/CodeSystem/LibraryTypesCodes";

/// Seeds `n` Patients (`p-0000`..`p-{n-1}`) and `n` Observations (`o-0000`..`o-{n-1}`)
/// in `tenant_id`.
pub async fn seed_patients_and_observations(
    storage: &dyn ResourceStorage,
    tenant_id: &str,
    n: usize,
) {
    let ctx = TenantContext::new(TenantId::new(tenant_id), TenantPermissions::full_access());
    for i in 0..n {
        storage
            .create(
                &ctx,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": format!("p-{i:04}"),
                    "gender": if i % 2 == 0 { "female" } else { "male" }
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed patient");
        storage
            .create(
                &ctx,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": format!("o-{i:04}"),
                    "status": "final",
                    "subject": {"reference": format!("Patient/p-{i:04}")},
                    "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]}
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed observation");
    }
}

pub fn parse_rfc8941_dict(raw: &str) -> HashMap<String, String> {
    raw.split(',')
        .filter_map(|part| {
            let (k, v) = part.trim().split_once('=')?;
            Some((k.trim().to_string(), v.trim().to_string()))
        })
        .collect()
}

pub fn patient_view(url: &str) -> Value {
    json!({
        "resourceType": "ViewDefinition",
        "url": url,
        "name": "patients_flat",
        "status": "active",
        "resource": "Patient",
        "select": [{
            "column": [
                {"name": "patient_id", "path": "id", "type": "id"},
                {"name": "gender", "path": "gender", "type": "code"}
            ]
        }]
    })
}

pub fn observation_view(url: &str) -> Value {
    json!({
        "resourceType": "ViewDefinition",
        "url": url,
        "name": "observations_flat",
        "status": "active",
        "resource": "Observation",
        "select": [{
            "column": [
                {"name": "obs_id", "path": "id", "type": "id"},
                {"name": "patient_id", "path": "subject.getReferenceKey(Patient)", "type": "string"},
                {"name": "code", "path": "code.coding.first().code", "type": "code"}
            ]
        }]
    })
}

/// Builds a `Parameters` body invoking `$sql-run` with an inline `sql-query`
/// Library (`subjectResource`) and inline `context` ViewDefinitions.
pub fn inline_library_parameters(
    sql: &str,
    deps: &[(&str, Value)],
    format: &str,
    limit: Option<usize>,
) -> Value {
    let related: Vec<Value> = deps
        .iter()
        .map(|(label, vd)| {
            json!({
                "type": "depends-on",
                "label": label,
                "resource": vd["url"].as_str().expect("dep vd url")
            })
        })
        .collect();
    let library = json!({
        "resourceType": "Library",
        "status": "active",
        "type": {"coding": [{"system": LIB_TYPE_SYSTEM, "code": "sql-query"}]},
        "relatedArtifact": related,
        "content": [{
            "contentType": "application/sql",
            "data": B64.encode(sql.as_bytes())
        }]
    });
    let mut parameters = vec![
        json!({"name": "subjectResource", "resource": library}),
        json!({"name": "_format", "valueCode": format}),
    ];
    if let Some(lim) = limit {
        parameters.push(json!({"name": "_limit", "valueInteger": lim}));
    }
    for (_, vd) in deps {
        parameters.push(json!({"name": "context", "resource": vd}));
    }
    json!({
        "resourceType": "Parameters",
        "parameter": parameters
    })
}

/// Runs the core inline Library prefix peek assertions against `server` under
/// `tenant_id`, expecting `seeded_patients` Patients and `seeded_observations`
/// Observations already created in that tenant.
pub async fn assert_inline_library_peek_contract(
    server: &TestServer,
    tenant_id: &str,
    seeded_patients: usize,
    seeded_observations: usize,
) {
    let tid = HeaderValue::from_str(tenant_id).expect("tenant header");
    let pt_vd = patient_view("http://example.org/ViewDefinition/shared-pts");
    let obs_vd = observation_view("http://example.org/ViewDefinition/shared-obs");

    // 1. RowWise `SELECT * FROM pts` full fit -> complete=?1, basis=all, fidelity=exact.
    let body_all = inline_library_parameters(
        "SELECT * FROM pts",
        &[("pts", pt_vd.clone())],
        "json",
        Some(100),
    );
    let resp_all = server
        .post("/$sql-run")
        .add_header(X_TENANT_ID, tid.clone())
        .add_header(PREFER, HeaderValue::from_static("peek, wait=5"))
        .json(&body_all)
        .await;
    resp_all.assert_status(StatusCode::OK);
    let dict_all = parse_rfc8941_dict(resp_all.header("x-hfs-peek").to_str().unwrap());
    assert_eq!(dict_all.get("complete").map(String::as_str), Some("?1"));
    assert_eq!(dict_all.get("stop").map(String::as_str), Some("end"));
    assert_eq!(dict_all.get("basis").map(String::as_str), Some("all"));
    assert_eq!(dict_all.get("fidelity").map(String::as_str), Some("exact"));
    assert_eq!(
        dict_all.get("rows").map(String::as_str),
        Some(seeded_patients.to_string().as_str())
    );
    assert_eq!(
        resp_all.header("preference-applied").to_str().unwrap(),
        "peek=prefix, wait=5"
    );
    assert_eq!(
        resp_all.header(header::CACHE_CONTROL).to_str().unwrap(),
        "no-store"
    );
    let rows_all: Vec<Value> = serde_json::from_str(&resp_all.text()).unwrap();
    assert_eq!(rows_all.len(), seeded_patients);

    // 2. RowWise `_limit=1` CSV column-name read.
    let body_one = inline_library_parameters(
        "SELECT * FROM pts",
        &[("pts", pt_vd.clone())],
        "csv",
        Some(1),
    );
    let resp_one = server
        .post("/$sql-run")
        .add_header(X_TENANT_ID, tid.clone())
        .add_header(PREFER, HeaderValue::from_static("peek"))
        .json(&body_one)
        .await;
    resp_one.assert_status(StatusCode::OK);
    let dict_one = parse_rfc8941_dict(resp_one.header("x-hfs-peek").to_str().unwrap());
    assert_eq!(dict_one.get("rows").map(String::as_str), Some("1"));
    if seeded_patients > 1 {
        assert_eq!(dict_one.get("stop").map(String::as_str), Some("rows"));
        assert_eq!(dict_one.get("complete").map(String::as_str), Some("?0"));
    }
    let csv_text = resp_one.text();
    let csv_lines: Vec<&str> = csv_text.lines().collect();
    assert_eq!(csv_lines.len(), 2);
    assert!(csv_lines[0].contains("patient_id"));
    assert!(csv_lines[0].contains("gender"));

    // 3. OneShot aggregate `SELECT count(*) AS n FROM pts`.
    let body_agg = inline_library_parameters(
        "SELECT count(*) AS n FROM pts",
        &[("pts", pt_vd.clone())],
        "json",
        Some(10),
    );
    let resp_agg = server
        .post("/$sql-run")
        .add_header(X_TENANT_ID, tid.clone())
        .add_header(PREFER, HeaderValue::from_static("peek"))
        .json(&body_agg)
        .await;
    resp_agg.assert_status(StatusCode::OK);
    let dict_agg = parse_rfc8941_dict(resp_agg.header("x-hfs-peek").to_str().unwrap());
    assert_eq!(dict_agg.get("complete").map(String::as_str), Some("?1"));
    assert_eq!(dict_agg.get("basis").map(String::as_str), Some("all"));
    assert_eq!(dict_agg.get("fidelity").map(String::as_str), Some("exact"));
    let agg_rows: Vec<Value> = serde_json::from_str(&resp_agg.text()).unwrap();
    assert_eq!(agg_rows.len(), 1);
    assert_eq!(agg_rows[0]["n"], json!(seeded_patients));

    // 4. OneShot join over pts and obs.
    if seeded_observations > 0 {
        let body_join = inline_library_parameters(
            "SELECT p.patient_id, o.obs_id FROM pts p INNER JOIN obs o ON p.patient_id = o.patient_id",
            &[("pts", pt_vd.clone()), ("obs", obs_vd)],
            "json",
            Some(100),
        );
        let resp_join = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, tid.clone())
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&body_join)
            .await;
        resp_join.assert_status(StatusCode::OK);
        let dict_join = parse_rfc8941_dict(resp_join.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(dict_join.get("basis").map(String::as_str), Some("all"));
        assert_eq!(dict_join.get("complete").map(String::as_str), Some("?1"));
        assert!(!dict_join.contains_key("joins"));
    }

    // 5. Non-peek inline Library emits NO X-HFS-Peek and NO Preference-Applied.
    let resp_plain = server
        .post("/$sql-run")
        .add_header(X_TENANT_ID, tid)
        .json(&body_all)
        .await;
    resp_plain.assert_status(StatusCode::OK);
    assert!(resp_plain.maybe_header("x-hfs-peek").is_none());
    assert!(resp_plain.maybe_header("preference-applied").is_none());
}

/// Runs a capped multi-relation join peek against `server` (configured with
/// `sof_peek_max_resources = max_resources`, strictly less than the seeded
/// count) and asserts `basis=prefix`, `stop=scan`, `fidelity=subset`,
/// `joins=unaligned`, and `complete=?0`.
pub async fn assert_inline_library_peek_capped_join(
    server: &TestServer,
    tenant_id: &str,
    max_resources: usize,
) {
    let tid = HeaderValue::from_str(tenant_id).expect("tenant header");
    let pt_vd = patient_view("http://example.org/ViewDefinition/shared-capped-pts");
    let obs_vd = observation_view("http://example.org/ViewDefinition/shared-capped-obs");

    let body_join = inline_library_parameters(
        "SELECT p.patient_id, o.obs_id FROM pts p INNER JOIN obs o ON p.patient_id = o.patient_id",
        &[("pts", pt_vd), ("obs", obs_vd)],
        "json",
        Some(100),
    );
    let resp = server
        .post("/$sql-run")
        .add_header(X_TENANT_ID, tid)
        .add_header(PREFER, HeaderValue::from_static("peek, wait=5"))
        .json(&body_join)
        .await;
    resp.assert_status(StatusCode::OK);
    let dict = parse_rfc8941_dict(resp.header("x-hfs-peek").to_str().unwrap());
    assert_eq!(dict.get("basis").map(String::as_str), Some("prefix"));
    assert_eq!(dict.get("stop").map(String::as_str), Some("scan"));
    assert_eq!(dict.get("fidelity").map(String::as_str), Some("subset"));
    assert_eq!(dict.get("joins").map(String::as_str), Some("unaligned"));
    assert_eq!(dict.get("complete").map(String::as_str), Some("?0"));
    assert_eq!(
        dict.get("resources").map(String::as_str),
        Some((max_resources * 2).to_string().as_str())
    );
    let rows: Vec<Value> = serde_json::from_str(&resp.text()).unwrap();
    assert_eq!(rows.len(), max_resources);
}

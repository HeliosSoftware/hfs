//! The SQL Library page's *Reads from* rows for terminology dependencies
//! (#3075): the terminology server is asked with the server's own
//! credentials, so a kind is looked up and shown only to a caller who may
//! search it — the rule `$sql-run` applies to the same dependency.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

const LIBRARY_TYPES_SYSTEM: &str =
    "http://hl7.org/fhir/uv/sql-on-fhir/CodeSystem/LibraryTypesCodes";

/// How many requests of each kind the stub terminology server answered.
#[derive(Default)]
struct Hits {
    expand: AtomicUsize,
    concept_map: AtomicUsize,
}

impl Hits {
    fn expand(&self) -> usize {
        self.expand.load(Ordering::SeqCst)
    }

    fn concept_map(&self) -> usize {
        self.concept_map.load(Ordering::SeqCst)
    }
}

/// A loopback terminology server: `POST ValueSet/$expand` expands only
/// `http://example.org/ValueSet/cardio` (404 otherwise), and `GET
/// ConceptMap?url=` holds only `http://example.org/ConceptMap/ids-to-icd`.
/// Every request is counted in the returned [`Hits`].
async fn mock_terminology() -> (String, Arc<Hits>) {
    let hits = Arc::new(Hits::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let expand_hits = hits.clone();
    let concept_map_hits = hits.clone();
    let app = Router::new()
        .route(
            "/ValueSet/$expand",
            axum::routing::post(move |body: String| {
                let hits = expand_hits.clone();
                async move {
                    hits.expand.fetch_add(1, Ordering::SeqCst);
                    let params: Value = serde_json::from_str(&body).unwrap_or_default();
                    let url = params["parameter"][0]["valueUri"].as_str().unwrap_or("");
                    if url == "http://example.org/ValueSet/cardio" {
                        (
                            StatusCode::OK,
                            serde_json::json!({
                                "resourceType": "ValueSet", "url": url,
                                "name": "Cardio", "title": "Cardiology codes",
                                "expansion": {"total": 2}
                            })
                            .to_string(),
                        )
                    } else {
                        (StatusCode::NOT_FOUND, String::new())
                    }
                }
            }),
        )
        .route(
            "/ConceptMap",
            axum::routing::get(
                move |axum::extract::Query(query): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >| {
                    let hits = concept_map_hits.clone();
                    async move {
                        hits.concept_map.fetch_add(1, Ordering::SeqCst);
                        let url = query.get("url").map(String::as_str).unwrap_or("");
                        let entry = if url == "http://example.org/ConceptMap/ids-to-icd" {
                            serde_json::json!([{"resource": {
                                "resourceType": "ConceptMap", "url": url, "name": "IdsToIcd"
                            }}])
                        } else {
                            serde_json::json!([])
                        };
                        serde_json::json!({"resourceType": "Bundle", "entry": entry}).to_string()
                    }
                },
            ),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), hits)
}

fn view_definition() -> Value {
    serde_json::json!({
        "resourceType": "ViewDefinition", "id": "vd1", "name": "patients_flat",
        "status": "active", "resource": "Patient",
        "url": "http://example.org/ViewDefinition/patients_flat",
        "select": [{"column": [{"name": "id", "path": "getResourceKey()"}]}],
    })
}

/// A SQL Query depending on a stored ViewDefinition (`v`), a value set the
/// terminology server expands (`cardio`), a concept map it holds (`icd`) and
/// a canonical nothing answers to (`missing`).
fn library() -> Value {
    serde_json::json!({
        "resourceType": "Library", "id": "q1", "name": "cardio_patients", "status": "active",
        "type": {"coding": [{"system": LIBRARY_TYPES_SYSTEM, "code": "sql-query"}]},
        "content": [{"contentType": "application/sql", "data": BASE64.encode("SELECT * FROM v")}],
        "relatedArtifact": [
            {"type": "depends-on", "label": "v", "resource": "http://example.org/ViewDefinition/patients_flat"},
            {"type": "depends-on", "label": "cardio", "resource": "http://example.org/ValueSet/cardio"},
            {"type": "depends-on", "label": "icd", "resource": "http://example.org/ConceptMap/ids-to-icd"},
            {"type": "depends-on", "label": "missing", "resource": "http://example.org/ValueSet/nope"},
        ],
    })
}

fn principal(scopes: &str) -> helios_auth::Principal {
    helios_auth::Principal {
        subject: "analyst".to_string(),
        issuer: "https://idp.example.com".to_string(),
        scopes: helios_auth::ScopeSet::parse(scopes),
        expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
        ..Default::default()
    }
}

/// The *Reads from* card of the SQL Query page, as rendered for a caller
/// with `scopes` (`None`: no principal at all, as with authentication off),
/// and what the terminology server was asked while rendering it.
async fn reads_from(scopes: Option<&str>) -> (String, Arc<Hits>) {
    let (terminology, hits) = mock_terminology().await;
    let source = helios_ui::StaticConformanceSource::empty()
        .with(
            "ViewDefinition",
            helios_fhir::FhirVersion::R4,
            vec![view_definition()],
        )
        .with("Library", helios_fhir::FhirVersion::R4, vec![library()]);
    let mut app = helios_ui::mount_with_conformance_source(
        Router::new(),
        "9.9.9",
        Some(std::path::PathBuf::from("../../data")),
        helios_ui::NlSearch {
            enabled: true,
            configured: true,
            model: "test-model".to_string(),
        },
        None,
        None,
        "default".to_string(),
        Arc::new(source),
        helios_fhir::FhirVersion::R4,
        Some(terminology),
        "http://localhost:8080".to_string(),
        None,
    );
    if let Some(scopes) = scopes {
        app = app.layer(axum::Extension(principal(scopes)));
    }

    let response = app
        .oneshot(
            Request::get("/ui/sql/queries?lib=q1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let html = String::from_utf8(bytes.to_vec()).unwrap();
    let start = html.find(r#"id="lib-tables""#).expect("the Tables card");
    let end = html[start..]
        .find(r#"id="lib-tables-add-table""#)
        .expect("the Add table form")
        + start;
    (html[start..end].to_string(), hits)
}

/// The `<li>` of the *Reads from* row declared under `alias`.
fn row(reads_from: &str, alias: &str) -> String {
    let start = reads_from
        .find(&format!(
            r#"<code class="lib-tables__alias">{alias}</code>"#
        ))
        .unwrap_or_else(|| panic!("no row for {alias}: {reads_from}"));
    let row_start = reads_from[..start].rfind("<li").unwrap();
    let row_end = start + reads_from[start..].find("</li>").unwrap();
    reads_from[row_start..row_end].to_string()
}

fn assert_not_looked_up(reads_from: &str, alias: &str) {
    let row = row(reads_from, alias);
    assert!(row.contains("Not looked up"), "{row}");
    assert!(row.contains("row--alert"), "{row}");
    assert!(!row.contains("Not found"), "{row}");
    assert!(!row.contains("tag--type"), "{row}");
}

fn assert_value_set_shown(reads_from: &str) {
    let cardio = row(reads_from, "cardio");
    assert!(
        cardio.contains(r#"<span class="tag tag--type">ValueSet</span>"#),
        "{cardio}"
    );
    assert!(cardio.contains("Cardiology codes"), "{cardio}");
}

fn assert_concept_map_shown(reads_from: &str) {
    let icd = row(reads_from, "icd");
    assert!(
        icd.contains(r#"<span class="tag tag--type">ConceptMap</span>"#),
        "{icd}"
    );
    assert!(icd.contains("IdsToIcd"), "{icd}");
}

fn assert_stored_view_definition_shown(reads_from: &str) {
    let v = row(reads_from, "v");
    assert!(v.contains("patients_flat"), "{v}");
    assert!(!v.contains("row--alert"), "{v}");
}

#[tokio::test]
async fn a_session_that_may_search_neither_kind_causes_no_lookup_and_sees_no_terminology_row() {
    for scopes in [
        "openid",
        "user/Library.rs user/ViewDefinition.rs",
        "patient/*.rs",
        "user/ValueSet.c user/ConceptMap.r",
    ] {
        let (reads_from, hits) = reads_from(Some(scopes)).await;
        assert_eq!(hits.expand(), 0, "{scopes}");
        assert_eq!(hits.concept_map(), 0, "{scopes}");
        for alias in ["cardio", "icd", "missing"] {
            assert_not_looked_up(&reads_from, alias);
        }
        assert!(!reads_from.contains("Cardiology codes"), "{scopes}");
        assert!(!reads_from.contains("IdsToIcd"), "{scopes}");
        assert_stored_view_definition_shown(&reads_from);
    }
}

#[tokio::test]
async fn a_value_set_grant_shows_value_sets_and_never_asks_for_a_concept_map() {
    let (reads_from, hits) = reads_from(Some("user/ValueSet.rs")).await;
    assert_value_set_shown(&reads_from);
    assert_eq!(hits.concept_map(), 0);
    assert_not_looked_up(&reads_from, "icd");
    assert!(!reads_from.contains("IdsToIcd"), "{reads_from}");
    assert_not_looked_up(&reads_from, "missing");
    assert_stored_view_definition_shown(&reads_from);
}

#[tokio::test]
async fn a_concept_map_grant_shows_concept_maps_and_never_expands_a_value_set() {
    let (reads_from, hits) = reads_from(Some("user/ConceptMap.rs")).await;
    assert_concept_map_shown(&reads_from);
    assert_eq!(hits.expand(), 0);
    assert_not_looked_up(&reads_from, "cardio");
    assert!(!reads_from.contains("Cardiology codes"), "{reads_from}");
    assert_not_looked_up(&reads_from, "missing");
    assert_stored_view_definition_shown(&reads_from);
}

#[tokio::test]
async fn a_grant_on_both_kinds_shows_both_and_reports_an_unknown_canonical_as_not_found() {
    for scopes in ["user/ValueSet.rs user/ConceptMap.rs", "system/*.rs"] {
        let (reads_from, _hits) = reads_from(Some(scopes)).await;
        assert_value_set_shown(&reads_from);
        assert_concept_map_shown(&reads_from);
        let missing = row(&reads_from, "missing");
        assert!(missing.contains("Not found"), "{scopes}: {missing}");
        assert!(!missing.contains("Not looked up"), "{scopes}: {missing}");
    }
}

#[tokio::test]
async fn with_authentication_off_every_dependency_is_looked_up() {
    let (reads_from, _hits) = reads_from(None).await;
    assert_value_set_shown(&reads_from);
    assert_concept_map_shown(&reads_from);
    let missing = row(&reads_from, "missing");
    assert!(missing.contains("Not found"), "{missing}");
}

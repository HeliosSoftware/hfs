//! Handler for `POST /ConceptMap/$closure`.
//!
//! Accepts a FHIR Parameters resource containing a `name` (required) and zero
//! or more `concept` parameters (each a `valueCoding` with `system` and `code`).
//! Returns a FHIR Parameters resource with a `return` parameter holding a
//! ConceptMap resource that represents the transitive closure of the input
//! concepts — i.e., all ancestor-descendant pairs found in the hierarchy for
//! the given code systems.
//!
//! # FHIR specification
//! <https://hl7.org/fhir/conceptmap-operation-closure.html>

use axum::{
    Json,
    extract::{RawQuery, State},
    http::{HeaderMap, header},
    response::Response,
};
use helios_persistence::tenant::TenantContext;
use serde_json::{Value, json};

use crate::error::HtsError;
use crate::state::AppState;
use crate::traits::{ConceptMapOperations, TerminologyBackend};
use crate::types::{ClosureRequest, CodingConcept};

use super::format::{fhir_respond, negotiate_format};
use super::params::extract_parameter_array;

/// Most `concept` parameters one `$closure` request may carry. Each distinct
/// code costs one ancestor walk, and the answer pairs every code with every
/// other.
pub const MAX_CLOSURE_CONCEPTS: usize = 1000;

/// POST /ConceptMap/$closure
pub async fn closure_handler<B: TerminologyBackend>(
    State(state): State<AppState<B>>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response, HtsError> {
    let params = extract_parameter_array(&body)?;
    super::params::ensure_scalar_params_within_limit(&params)?;

    // `name` is required.
    let name = params
        .iter()
        .find(|p| p.get("name").and_then(|v| v.as_str()) == Some("name"))
        .and_then(|p| {
            p.get("valueString")
                .or_else(|| p.get("valueId"))
                .and_then(|v| v.as_str())
        })
        .map(|s| s.to_string())
        .ok_or_else(|| HtsError::InvalidRequest("Missing required parameter: name".into()))?;

    // Collect all `concept` parameters (each is a valueCoding with system + code).
    let concepts: Vec<CodingConcept> = params
        .iter()
        .filter(|p| p.get("name").and_then(|v| v.as_str()) == Some("concept"))
        .filter_map(|p| {
            let coding = p.get("valueCoding")?;
            let system = coding.get("system")?.as_str()?.to_string();
            let code = coding.get("code")?.as_str()?.to_string();
            let display = coding
                .get("display")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            Some(CodingConcept {
                system,
                code,
                display,
            })
        })
        .collect();
    if concepts.len() > MAX_CLOSURE_CONCEPTS {
        return Err(HtsError::TooCostly(format!(
            "$closure accepts at most {MAX_CLOSURE_CONCEPTS} concepts per request, got {}",
            concepts.len()
        )));
    }

    // Optional `version` parameter.
    let version = params
        .iter()
        .find(|p| p.get("name").and_then(|v| v.as_str()) == Some("version"))
        .and_then(|p| p.get("valueString").and_then(|v| v.as_str()))
        .map(|s| s.to_string());

    let req = ClosureRequest {
        name,
        concept: concepts,
        version,
    };

    let ctx = TenantContext::system();
    let resp = ConceptMapOperations::closure(state.backend(), &ctx, req).await?;

    // ── Build FHIR Parameters response ─────────────────────────────────────────
    let mut parameter: Vec<Value> = Vec::new();

    if let Some(concept_map) = resp.concept_map {
        parameter.push(json!({
            "name": "return",
            "resource": concept_map
        }));
    }

    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let format = negotiate_format(raw.as_deref(), accept);
    Ok(fhir_respond(
        json!({
            "resourceType": "Parameters",
            "parameter": parameter
        }),
        format,
    ))
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, http::Request, routing::post};
    use tower::ServiceExt;

    use crate::backends::sqlite::SqliteTerminologyBackend;
    use crate::state::AppState;

    fn make_app() -> Router {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        {
            let conn = backend.pool().get().unwrap();
            conn.execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at)
                 VALUES ('cs1', 'http://example.org/cs', '1.0', 'Test CS',
                         'active', 'complete', '2024-01-01', '2024-01-01');

                 INSERT INTO concepts (id, system_id, code, display)
                 VALUES (1, 'cs1', 'A', 'Alpha'),
                        (2, 'cs1', 'B', 'Beta'),
                        (3, 'cs1', 'C', 'Gamma'),
                        (4, 'cs1', 'D', 'Delta');

                 -- Hierarchy: A → B → C (D is unrelated)
                 INSERT INTO concept_hierarchy (system_id, parent_code, child_code)
                 VALUES ('cs1', 'A', 'B'),
                        ('cs1', 'B', 'C');",
            )
            .unwrap();
        }
        let state = AppState::new(backend);
        Router::new()
            .route(
                "/ConceptMap/$closure",
                post(closure_handler::<SqliteTerminologyBackend>),
            )
            .with_state(state)
    }

    async fn post_json(app: Router, uri: &str, body: Value) -> axum::response::Response {
        app.oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
    }

    async fn body_json(response: axum::response::Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn concept_param(system: &str, code: &str) -> Value {
        json!({
            "name": "concept",
            "valueCoding": {
                "system": system,
                "code": code
            }
        })
    }

    // ── Happy path ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn closure_returns_parameters_resource() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "name", "valueString": "my-closure"}
            ]
        });

        let resp = post_json(app, "/ConceptMap/$closure", body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        assert_eq!(json["resourceType"], "Parameters");
    }

    #[tokio::test]
    async fn closure_empty_concepts_returns_empty_concept_map() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "name", "valueString": "my-closure"}
            ]
        });

        let resp = post_json(app, "/ConceptMap/$closure", body).await;
        let json = body_json(resp).await;

        let params = json["parameter"].as_array().unwrap();
        let ret = params.iter().find(|p| p["name"] == "return").unwrap();
        assert_eq!(ret["resource"]["resourceType"], "ConceptMap");
        assert_eq!(ret["resource"]["group"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn closure_three_codes_returns_subsumption_pairs() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "name", "valueString": "test"},
                concept_param("http://example.org/cs", "A"),
                concept_param("http://example.org/cs", "B"),
                concept_param("http://example.org/cs", "C")
            ]
        });

        let resp = post_json(app, "/ConceptMap/$closure", body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let ret = params.iter().find(|p| p["name"] == "return").unwrap();
        let cm = &ret["resource"];
        let groups = cm["group"].as_array().unwrap();
        assert!(!groups.is_empty(), "Expected at least one group");

        // Collect all ancestor→descendant pairs.
        let mut pairs: Vec<(String, String)> = Vec::new();
        for group in groups {
            for elem in group["element"].as_array().unwrap() {
                let ancestor = elem["code"].as_str().unwrap().to_string();
                for target in elem["target"].as_array().unwrap() {
                    pairs.push((
                        ancestor.clone(),
                        target["code"].as_str().unwrap().to_string(),
                    ));
                }
            }
        }

        assert!(pairs.contains(&("A".into(), "B".into())), "A subsumes B");
        assert!(
            pairs.contains(&("A".into(), "C".into())),
            "A subsumes C (transitive)"
        );
        assert!(pairs.contains(&("B".into(), "C".into())), "B subsumes C");
    }

    #[tokio::test]
    async fn closure_unrelated_codes_produce_empty_groups() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "name", "valueString": "test"},
                concept_param("http://example.org/cs", "A"),
                concept_param("http://example.org/cs", "D")
            ]
        });

        let resp = post_json(app, "/ConceptMap/$closure", body).await;
        let json = body_json(resp).await;

        let params = json["parameter"].as_array().unwrap();
        let ret = params.iter().find(|p| p["name"] == "return").unwrap();
        let groups = ret["resource"]["group"].as_array().unwrap();
        assert_eq!(
            groups.len(),
            0,
            "A and D are unrelated — no subsumption pairs"
        );
    }

    #[tokio::test]
    async fn closure_concept_map_has_correct_name() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "name", "valueString": "my-named-closure"},
                concept_param("http://example.org/cs", "A"),
                concept_param("http://example.org/cs", "B")
            ]
        });

        let resp = post_json(app, "/ConceptMap/$closure", body).await;
        let json = body_json(resp).await;

        let params = json["parameter"].as_array().unwrap();
        let ret = params.iter().find(|p| p["name"] == "return").unwrap();
        assert_eq!(ret["resource"]["name"], "my-named-closure");
    }

    // ── Error cases ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn closure_missing_name_returns_400() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                concept_param("http://example.org/cs", "A")
            ]
        });

        let resp = post_json(app, "/ConceptMap/$closure", body).await;
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn closure_wrong_resource_type_returns_400() {
        let app = make_app();
        let body = json!({"resourceType": "ConceptMap", "parameter": []});

        let resp = post_json(app, "/ConceptMap/$closure", body).await;
        assert_eq!(resp.status(), 400);
    }

    fn closure_of(codes: impl IntoIterator<Item = String>) -> Value {
        let mut parameter = vec![json!({"name": "name", "valueString": "bounded"})];
        parameter.extend(
            codes
                .into_iter()
                .map(|code| concept_param("http://example.org/cs", &code)),
        );
        json!({"resourceType": "Parameters", "parameter": parameter})
    }

    /// Past the cap the request is refused before any ancestor walk: the
    /// pairwise loop it replaced ran one recursive query per ordered pair.
    #[tokio::test]
    async fn closure_past_the_concept_cap_is_too_costly() {
        let body = closure_of((0..=MAX_CLOSURE_CONCEPTS).map(|i| format!("X{i}")));
        let resp = post_json(make_app(), "/ConceptMap/$closure", body).await;
        assert_eq!(resp.status(), 422);
        let json = body_json(resp).await;
        assert_eq!(json["issue"][0]["code"], "too-costly", "{json}");
    }

    /// At the cap the request is served, with one walk per distinct code.
    #[tokio::test]
    async fn closure_at_the_concept_cap_is_served() {
        let codes = (0..MAX_CLOSURE_CONCEPTS - 3)
            .map(|i| format!("X{i}"))
            .chain(["A", "B", "C"].map(String::from));
        let resp = post_json(make_app(), "/ConceptMap/$closure", closure_of(codes)).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let group = &json["parameter"][0]["resource"]["group"][0];
        assert_eq!(group["element"].as_array().unwrap().len(), 2, "{group}");
    }

    /// A chain of `len` codes `n0` ← `n1` ← … in its own code system, with
    /// the `$closure` request that lists every one of them.
    fn chain_app(len: usize) -> (Router, Value) {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        {
            let conn = backend.pool().get().unwrap();
            conn.execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at)
                 VALUES ('chain', 'http://example.org/chain', '1.0', 'Chain',
                         'active', 'complete', '2024-01-01', '2024-01-01');",
            )
            .unwrap();
            for i in 0..len {
                conn.execute(
                    "INSERT INTO concepts (system_id, code, display) VALUES ('chain', ?1, ?1)",
                    rusqlite::params![format!("n{i}")],
                )
                .unwrap();
            }
            for i in 1..len {
                conn.execute(
                    "INSERT INTO concept_hierarchy (system_id, parent_code, child_code)
                     VALUES ('chain', ?1, ?2)",
                    rusqlite::params![format!("n{}", i - 1), format!("n{i}")],
                )
                .unwrap();
            }
        }
        let app = Router::new()
            .route(
                "/ConceptMap/$closure",
                post(closure_handler::<SqliteTerminologyBackend>),
            )
            .with_state(AppState::new(backend));
        let mut parameter = vec![json!({"name": "name", "valueString": "chain"})];
        parameter
            .extend((0..len).map(|i| concept_param("http://example.org/chain", &format!("n{i}"))));
        (
            app,
            json!({"resourceType": "Parameters", "parameter": parameter}),
        )
    }

    /// The shortest chain whose closure holds more targets than the answer
    /// may: a chain of `n` codes has `n·(n−1)/2` ancestor/descendant pairs.
    fn shortest_chain_past_the_target_limit() -> usize {
        let limit = crate::backends::closure::MAX_CLOSURE_TARGETS;
        (2usize..)
            .find(|n| n * (n - 1) / 2 > limit)
            .expect("some chain is long enough")
    }

    /// A hierarchy in which the input codes are all related is refused once
    /// its pairs pass the answer's bound, well inside the concept cap.
    #[tokio::test]
    async fn closure_past_the_target_limit_is_too_costly() {
        let len = shortest_chain_past_the_target_limit();
        assert!(len <= MAX_CLOSURE_CONCEPTS, "{len}");
        let (app, body) = chain_app(len);
        let resp = post_json(app, "/ConceptMap/$closure", body).await;
        assert_eq!(resp.status(), 422);
        let json = body_json(resp).await;
        assert_eq!(json["resourceType"], "OperationOutcome", "{json}");
        assert_eq!(json["issue"][0]["code"], "too-costly", "{json}");
    }

    /// One code fewer and the same hierarchy is answered in full.
    #[tokio::test]
    async fn closure_within_the_target_limit_is_served_in_full() {
        let len = shortest_chain_past_the_target_limit() - 1;
        let (app, body) = chain_app(len);
        let resp = post_json(app, "/ConceptMap/$closure", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let elements = json["parameter"][0]["resource"]["group"][0]["element"]
            .as_array()
            .unwrap();
        let targets: usize = elements
            .iter()
            .map(|element| element["target"].as_array().unwrap().len())
            .sum();
        assert_eq!(targets, len * (len - 1) / 2);
    }

    /// A code sent twice is one element with its targets listed once.
    #[tokio::test]
    async fn closure_repeated_codes_are_paired_once() {
        let codes = ["A", "C", "A", "C"].map(String::from);
        let resp = post_json(make_app(), "/ConceptMap/$closure", closure_of(codes)).await;
        let json = body_json(resp).await;
        assert_eq!(
            json["parameter"][0]["resource"]["group"][0]["element"],
            json!([{"code": "A", "target": [{"code": "C", "equivalence": "subsumes"}]}])
        );
    }
}

//! Handler for `$closure`: `POST /$closure`, where the FHIR specification
//! defines the operation (system level), and `POST /ConceptMap/$closure`,
//! where its narrative posts the examples.
//!
//! The operation maintains a closure table the server keeps for the client
//! under a `name` (required). The request is a FHIR Parameters resource, and
//! what else it carries says what the call does:
//!
//! - nothing, or `reset` = true: initialise the table, emptying one of that
//!   name. `tx-resource` code systems sent with it are kept with the table
//!   and answer for their URL on every later call; `reset` with `concept`s
//!   then adds those to the emptied table;
//! - `concept` (each a `valueCoding` with `system` and `code`): add concepts.
//!   The answer holds the entries they make with the concepts already in the
//!   table, and the table's version moves on by one if any concept was new;
//! - `version`: resynchronise — every entry added after that version;
//! - `dispose` = true: delete the table.
//!
//! The answer is a ConceptMap, returned as the resource itself (the operation
//! has one output parameter, `return`), whose `version` is the table's
//! version. An entry is an `element` (the narrower code) with a `target` (a
//! code that subsumes it). A call other than an initialisation on a table
//! that was not initialised is answered `404`.
//!
//! # FHIR specification
//! <https://hl7.org/fhir/conceptmap-operation-closure.html> and
//! <https://hl7.org/fhir/terminology-service.html#closure>

use std::sync::Arc;
use std::time::Duration;

use axum::{
    Json,
    extract::{RawQuery, State},
    http::{HeaderMap, header},
    response::{IntoResponse, Response},
};
use helios_persistence::tenant::TenantContext;
use serde_json::Value;
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::error::{BUSY_RETRY_AFTER_SECS, HtsError};
use crate::state::AppState;
use crate::traits::{ConceptMapOperations, TerminologyBackend};
use crate::types::{CLOSURE_RELATION, ClosureConceptMap, ClosureRequest, CodingConcept};

use super::format::{ResponseFormat, negotiate_format, push_xml_escaped};
use super::params::{collect_resource_params, extract_parameter_array};

/// Most `concept` parameters one `$closure` request may carry. Each distinct
/// code costs one ancestor walk.
pub const MAX_CLOSURE_CONCEPTS: usize = 1000;

/// How many `$closure` answers may be built at once.
///
/// One answer holds up to `MAX_CLOSURE_TARGETS` targets, so the slots bound
/// what the requests being answered hold between them (#3506).
pub const CLOSURE_SLOTS: usize = 8;

/// How long a `$closure` request waits for a slot before it is refused. It
/// holds no database connection while it waits.
const CLOSURE_SLOT_WAIT: Duration = Duration::from_secs(BUSY_RETRY_AFTER_SECS);

/// The slots `$closure` answers are built in; see [`CLOSURE_SLOTS`].
#[derive(Clone)]
pub(crate) struct ClosureSlots {
    semaphore: Arc<Semaphore>,
    wait: Duration,
}

impl ClosureSlots {
    pub(crate) fn new(slots: usize, wait: Duration) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(slots)),
            wait,
        }
    }

    /// Waits for a slot, and refuses with [`HtsError::Busy`] when none frees
    /// up in time.
    pub(crate) async fn acquire(&self) -> Result<SemaphorePermit<'_>, HtsError> {
        match tokio::time::timeout(self.wait, self.semaphore.acquire()).await {
            Ok(Ok(permit)) => Ok(permit),
            _ => Err(HtsError::Busy(
                "Too many $closure requests are being answered; retry shortly".into(),
            )),
        }
    }
}

impl Default for ClosureSlots {
    fn default() -> Self {
        Self::new(CLOSURE_SLOTS, CLOSURE_SLOT_WAIT)
    }
}

/// The answer as FHIR JSON, written once into a buffer sized for it.
fn closure_json(concept_map: &ClosureConceptMap) -> Result<Vec<u8>, HtsError> {
    let capacity = 160 + concept_map.encoded_len_hint(40, 24, 70);
    let mut body = Vec::with_capacity(capacity);
    serde_json::to_writer(&mut body, concept_map)
        .map_err(|e| HtsError::Internal(format!("Failed to serialize $closure answer: {e}")))?;
    Ok(body)
}

/// The answer as FHIR XML, written once into a buffer sized for it. The
/// output is what [`super::format::json_to_fhir_xml`] gives for the JSON form.
fn closure_xml(concept_map: &ClosureConceptMap) -> String {
    fn primitive(out: &mut String, name: &str, value: &str) {
        out.push('<');
        out.push_str(name);
        out.push_str(" value=\"");
        push_xml_escaped(out, value);
        out.push_str("\"/>");
    }

    let capacity = 256 + concept_map.encoded_len_hint(51, 35, 100);
    let mut out = String::with_capacity(capacity);
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>");
    out.push_str("<ConceptMap xmlns=\"http://hl7.org/fhir\">");
    primitive(&mut out, "version", &concept_map.version.to_string());
    primitive(&mut out, "name", &concept_map.name);
    out.push_str("<status value=\"active\"/>");
    for group in &concept_map.group {
        out.push_str("<group>");
        primitive(&mut out, "source", group.system());
        primitive(&mut out, "target", group.system());
        for element in group.elements() {
            out.push_str("<element>");
            primitive(&mut out, "code", element.code());
            for target in element.targets() {
                out.push_str("<target>");
                primitive(&mut out, "code", target);
                primitive(&mut out, CLOSURE_RELATION.0, CLOSURE_RELATION.1);
                out.push_str("</target>");
            }
            out.push_str("</element>");
        }
        out.push_str("</group>");
    }
    out.push_str("</ConceptMap>");
    out
}

/// The HTTP response for a `$closure` answer in the negotiated format.
fn closure_response(
    concept_map: &ClosureConceptMap,
    format: ResponseFormat,
) -> Result<Response, HtsError> {
    Ok(match format {
        ResponseFormat::Json => (
            [(header::CONTENT_TYPE, "application/json")],
            closure_json(concept_map)?,
        )
            .into_response(),
        ResponseFormat::Xml => (
            [(header::CONTENT_TYPE, "application/fhir+xml; charset=utf-8")],
            closure_xml(concept_map),
        )
            .into_response(),
    })
}

fn named<'a>(params: &'a [Value], name: &str) -> Option<&'a Value> {
    params
        .iter()
        .find(|p| p.get("name").and_then(|v| v.as_str()) == Some(name))
}

/// Whether the boolean parameter `name` is sent as true.
fn flag(params: &[Value], name: &str) -> bool {
    named(params, name).is_some_and(|p| {
        p.get("valueBoolean").and_then(Value::as_bool) == Some(true)
            || p.get("valueString").and_then(Value::as_str) == Some("true")
    })
}

/// Reads the Parameters of a `$closure` request.
///
/// A `concept` that is not a Coding with a `system` and a `code` is refused
/// rather than skipped: a request left with no concept would otherwise be
/// read as one that initialises the table.
fn closure_request(params: &[Value]) -> Result<ClosureRequest, HtsError> {
    let name = named(params, "name")
        .and_then(|p| {
            p.get("valueString")
                .or_else(|| p.get("valueId"))
                .and_then(|v| v.as_str())
        })
        .map(|s| s.to_string())
        .ok_or_else(|| HtsError::InvalidRequest("Missing required parameter: name".into()))?;

    let mut concept = Vec::new();
    for p in params
        .iter()
        .filter(|p| p.get("name").and_then(|v| v.as_str()) == Some("concept"))
    {
        if concept.len() == MAX_CLOSURE_CONCEPTS {
            return Err(HtsError::TooCostly(format!(
                "$closure accepts at most {MAX_CLOSURE_CONCEPTS} concepts per request"
            )));
        }
        let coding = p.get("valueCoding");
        let part = |key: &str| {
            coding
                .and_then(|coding| coding.get(key))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
        };
        let (Some(system), Some(code)) = (part("system"), part("code")) else {
            return Err(HtsError::InvalidRequest(
                "$closure: each concept must be a valueCoding with a system and a code".into(),
            ));
        };
        concept.push(CodingConcept {
            system,
            code,
            display: part("display"),
        });
    }

    // `version` is a string in the operation's definition; a number is read
    // as the same thing.
    let version = named(params, "version").and_then(|p| {
        ["valueString", "valueId", "valueCode"]
            .iter()
            .find_map(|key| p.get(*key).and_then(|v| v.as_str()).map(str::to_string))
            .or_else(|| {
                ["valueInteger", "valueUnsignedInt", "valuePositiveInt"]
                    .iter()
                    .find_map(|key| p.get(*key).and_then(|v| v.as_u64()))
                    .map(|n| n.to_string())
            })
    });
    if named(params, "version").is_some() && version.is_none() {
        return Err(HtsError::InvalidRequest(
            "$closure: version must be a valueString".into(),
        ));
    }

    Ok(ClosureRequest {
        name,
        concept,
        version,
        reset: flag(params, "reset"),
        dispose: flag(params, "dispose"),
        tx_resources: collect_resource_params(params, "tx-resource"),
    })
}

/// POST /$closure and POST /ConceptMap/$closure
pub async fn closure_handler<B: TerminologyBackend>(
    State(state): State<AppState<B>>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response, HtsError> {
    let params = extract_parameter_array(&body)?;
    super::params::ensure_scalar_params_within_limit(&params)?;
    crate::modifiers::ensure_request_usable(&state, &params).await?;
    let req = closure_request(&params)?;

    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let format = negotiate_format(raw.as_deref(), accept);

    let _slot = state.closure_slots().acquire().await?;
    let ctx = TenantContext::system();
    let resp = ConceptMapOperations::closure(state.backend(), &ctx, req).await?;
    closure_response(&resp.concept_map, format)
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, http::Request, routing::post};
    use serde_json::json;
    use tower::ServiceExt;

    use crate::backends::sqlite::SqliteTerminologyBackend;
    use crate::operations::format::json_to_fhir_xml;
    use crate::state::AppState;
    use crate::types::ClosureGroup;

    const CS: &str = "http://example.org/cs";

    fn router(state: AppState<SqliteTerminologyBackend>) -> Router {
        Router::new()
            .route(
                "/$closure",
                post(closure_handler::<SqliteTerminologyBackend>),
            )
            .route(
                "/ConceptMap/$closure",
                post(closure_handler::<SqliteTerminologyBackend>),
            )
            .with_state(state)
    }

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
        router(AppState::new(backend))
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

    /// A request on table `name` with the given further parameters.
    fn closure_request_body(name: &str, more: Vec<Value>) -> Value {
        let mut parameter = vec![json!({"name": "name", "valueString": name})];
        parameter.extend(more);
        json!({"resourceType": "Parameters", "parameter": parameter})
    }

    /// A request on table `bounded` that adds `codes` of [`CS`], or
    /// initialises the table when there are none.
    fn closure_of(codes: impl IntoIterator<Item = String>) -> Value {
        closure_request_body(
            "bounded",
            codes
                .into_iter()
                .map(|code| concept_param(CS, &code))
                .collect(),
        )
    }

    /// Initialises table `bounded` and returns the app.
    async fn initialised(app: Router) -> Router {
        let resp = post_json(app.clone(), "/$closure", closure_of([])).await;
        assert_eq!(resp.status(), 200);
        app
    }

    fn target(code: &str) -> Value {
        json!({"code": code, CLOSURE_RELATION.0: CLOSURE_RELATION.1})
    }

    // ── Happy path ─────────────────────────────────────────────────────────────

    /// The answer is the ConceptMap itself, not a Parameters resource around
    /// it: the operation has a single output parameter named `return`.
    #[tokio::test]
    async fn closure_initialisation_returns_an_empty_concept_map_at_version_0() {
        for uri in ["/$closure", "/ConceptMap/$closure"] {
            let resp = post_json(make_app(), uri, closure_of([])).await;
            assert_eq!(resp.status(), 200, "{uri}");
            assert_eq!(
                body_json(resp).await,
                json!({
                    "resourceType": "ConceptMap",
                    "version": "0",
                    "name": "bounded",
                    "status": "active"
                }),
                "{uri}"
            );
        }
    }

    /// Both routes work on the same tables: the entry is the narrower code
    /// with the code that subsumes it as its target.
    #[tokio::test]
    async fn closure_adds_concepts_one_call_at_a_time_on_either_route() {
        let app = initialised(make_app()).await;
        let resp = post_json(app.clone(), "/$closure", closure_of(["B".into()])).await;
        assert_eq!(
            body_json(resp).await,
            json!({"resourceType": "ConceptMap", "version": "1", "name": "bounded", "status": "active"})
        );
        let resp = post_json(
            app.clone(),
            "/ConceptMap/$closure",
            closure_of(["A".into()]),
        )
        .await;
        assert_eq!(
            body_json(resp).await,
            json!({
                "resourceType": "ConceptMap",
                "version": "2",
                "name": "bounded",
                "status": "active",
                "group": [{
                    "source": CS,
                    "target": CS,
                    "element": [{"code": "B", "target": [target("A")]}]
                }]
            })
        );
        // Sent again, a concept adds nothing and the version stays.
        let resp = post_json(app.clone(), "/$closure", closure_of(["A".into()])).await;
        assert_eq!(body_json(resp).await["version"], "2");

        let resync = closure_request_body(
            "bounded",
            vec![json!({"name": "version", "valueString": "0"})],
        );
        let json = body_json(post_json(app, "/$closure", resync).await).await;
        assert_eq!(json["version"], "2");
        assert_eq!(
            json["group"][0]["element"],
            json!([{"code": "B", "target": [target("A")]}])
        );
    }

    #[tokio::test]
    async fn closure_three_codes_returns_subsumption_pairs() {
        let app = initialised(make_app()).await;
        let codes = ["A", "B", "C"].map(String::from);
        let resp = post_json(app, "/ConceptMap/$closure", closure_of(codes)).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        assert_eq!(json["version"], "1");
        assert_eq!(
            json["group"],
            json!([{
                "source": CS,
                "target": CS,
                "element": [
                    {"code": "B", "target": [target("A")]},
                    {"code": "C", "target": [target("A"), target("B")]}
                ]
            }])
        );
    }

    #[tokio::test]
    async fn closure_unrelated_codes_produce_no_group() {
        let app = initialised(make_app()).await;
        let codes = ["A", "D"].map(String::from);
        let json = body_json(post_json(app, "/$closure", closure_of(codes)).await).await;
        assert_eq!(json["version"], "1");
        assert!(json.get("group").is_none(), "{json}");
    }

    /// `reset` empties the table and adds the concepts sent with it; a
    /// `tx-resource` code system sent then is the hierarchy later calls use.
    #[tokio::test]
    async fn closure_reset_takes_concepts_and_keeps_the_code_system_sent_with_it() {
        let app = initialised(make_app()).await;
        post_json(
            app.clone(),
            "/$closure",
            closure_of(["A".into(), "B".into()]),
        )
        .await;

        let reset = closure_request_body(
            "bounded",
            vec![
                json!({"name": "reset", "valueBoolean": true}),
                json!({"name": "tx-resource", "resource": {
                    "resourceType": "CodeSystem",
                    "url": CS,
                    "content": "complete",
                    "concept": [{"code": "D", "concept": [{"code": "A"}]}]
                }}),
                concept_param(CS, "D"),
            ],
        );
        let json = body_json(post_json(app.clone(), "/$closure", reset).await).await;
        assert_eq!(json["version"], "1");
        assert!(json.get("group").is_none(), "{json}");

        // In the code system kept with the table A is below D, and B is not
        // below A as it is in the stored one.
        let resp = post_json(app, "/$closure", closure_of(["B".into(), "A".into()])).await;
        let json = body_json(resp).await;
        assert_eq!(json["version"], "2");
        assert_eq!(
            json["group"][0]["element"],
            json!([{"code": "A", "target": [target("D")]}])
        );
    }

    #[tokio::test]
    async fn closure_dispose_deletes_the_table() {
        let app = initialised(make_app()).await;
        post_json(app.clone(), "/$closure", closure_of(["A".into()])).await;
        let dispose = closure_request_body(
            "bounded",
            vec![json!({"name": "dispose", "valueBoolean": true})],
        );
        let resp = post_json(app.clone(), "/$closure", dispose).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(body_json(resp).await["version"], "0");

        let resp = post_json(app, "/$closure", closure_of(["B".into()])).await;
        assert_eq!(resp.status(), 404);
    }

    // ── Error cases ────────────────────────────────────────────────────────────

    /// A table has to be initialised before concepts are added to it or it is
    /// resynchronised.
    #[tokio::test]
    async fn closure_on_a_table_that_was_not_initialised_is_not_found() {
        let resync = closure_request_body(
            "bounded",
            vec![json!({"name": "version", "valueString": "0"})],
        );
        for body in [closure_of(["A".into()]), resync] {
            let resp = post_json(make_app(), "/$closure", body).await;
            assert_eq!(resp.status(), 404);
            let json = body_json(resp).await;
            assert_eq!(json["resourceType"], "OperationOutcome", "{json}");
            assert_eq!(json["issue"][0]["code"], "not-found", "{json}");
        }
    }

    #[tokio::test]
    async fn closure_missing_name_returns_400() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                concept_param(CS, "A")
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

    /// Requests that cannot be read as one call are refused, and leave the
    /// table as it was. A concept that is not a Coding is one of them: with
    /// it skipped, the request would be taken for an initialisation.
    #[tokio::test]
    async fn closure_requests_that_are_not_one_call_return_400() {
        let app = initialised(make_app()).await;
        post_json(app.clone(), "/$closure", closure_of(["A".into()])).await;
        let version = |v: &str| json!({"name": "version", "valueString": v});
        let dispose = json!({"name": "dispose", "valueBoolean": true});
        for more in [
            vec![json!({"name": "concept", "valueCode": "A"})],
            vec![json!({"name": "concept", "valueCoding": {"code": "A"}})],
            vec![concept_param(CS, "B"), version("0")],
            vec![concept_param(CS, "B"), dispose.clone()],
            vec![version("0"), dispose],
            vec![version("2")],
            vec![version("latest")],
            vec![json!({"name": "version", "valueBoolean": true})],
            vec![
                concept_param(CS, "B"),
                json!({"name": "tx-resource", "resource": {"resourceType": "CodeSystem", "url": CS}}),
            ],
        ] {
            let body = closure_request_body("bounded", more);
            let resp = post_json(app.clone(), "/$closure", body.clone()).await;
            assert_eq!(resp.status(), 400, "{body}");
        }
        for name in ["has space", ""] {
            let resp =
                post_json(app.clone(), "/$closure", closure_request_body(name, vec![])).await;
            assert_eq!(resp.status(), 400, "{name:?}");
        }
        let json = body_json(post_json(app, "/$closure", closure_of(["A".into()])).await).await;
        assert_eq!(json["version"], "1");
    }

    /// Past the cap the request is refused before any ancestor walk.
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
        let app = initialised(make_app()).await;
        let resp = post_json(app, "/ConceptMap/$closure", closure_of(codes)).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let group = &json["group"][0];
        assert_eq!(group["element"].as_array().unwrap().len(), 2, "{group}");
    }

    /// A chain of `len` codes `n0` ← `n1` ← … in its own code system, with
    /// an initialised table `chain` and the `$closure` request that adds
    /// every one of them to it.
    async fn chain_app(len: usize) -> (Router, Value) {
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
        let app = router(AppState::new(backend));
        let init = closure_request_body("chain", vec![]);
        assert_eq!(
            post_json(app.clone(), "/$closure", init).await.status(),
            200
        );
        let concepts = (0..len)
            .map(|i| concept_param("http://example.org/chain", &format!("n{i}")))
            .collect();
        (app, closure_request_body("chain", concepts))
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
    /// its pairs pass the answer's bound, well inside the concept cap, and
    /// nothing of the request is kept in the table.
    #[tokio::test]
    async fn closure_past_the_target_limit_is_too_costly() {
        let len = shortest_chain_past_the_target_limit();
        assert!(len <= MAX_CLOSURE_CONCEPTS, "{len}");
        let (app, body) = chain_app(len).await;
        let resp = post_json(app.clone(), "/ConceptMap/$closure", body).await;
        assert_eq!(resp.status(), 422);
        let json = body_json(resp).await;
        assert_eq!(json["resourceType"], "OperationOutcome", "{json}");
        assert_eq!(json["issue"][0]["code"], "too-costly", "{json}");

        let resync = closure_request_body(
            "chain",
            vec![json!({"name": "version", "valueString": "0"})],
        );
        let json = body_json(post_json(app, "/$closure", resync).await).await;
        assert_eq!(json["version"], "0", "{json}");
        assert!(json.get("group").is_none(), "{json}");
    }

    /// One code fewer and the same hierarchy is answered in full.
    #[tokio::test]
    async fn closure_within_the_target_limit_is_served_in_full() {
        let len = shortest_chain_past_the_target_limit() - 1;
        let (app, body) = chain_app(len).await;
        let resp = post_json(app, "/ConceptMap/$closure", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let elements = json["group"][0]["element"].as_array().unwrap();
        let targets: usize = elements
            .iter()
            .map(|element| element["target"].as_array().unwrap().len())
            .sum();
        assert_eq!(targets, len * (len - 1) / 2);
    }

    /// The answer for the chain of [`chain_app`], built as a JSON tree: every
    /// code but the first is narrower than each code before it. Elements and
    /// targets are in code order.
    fn chain_answer(len: usize) -> Value {
        let mut sources: Vec<usize> = (1..len).collect();
        sources.sort_by_key(|i| format!("n{i}"));
        let elements: Vec<Value> = sources
            .into_iter()
            .map(|i| {
                let mut above: Vec<String> = (0..i).map(|j| format!("n{j}")).collect();
                above.sort();
                let targets: Vec<Value> = above.iter().map(|code| target(code)).collect();
                json!({"code": format!("n{i}"), "target": targets})
            })
            .collect();
        json!({
            "resourceType": "ConceptMap",
            "version": "1",
            "name": "chain",
            "status": "active",
            "group": [{
                "source": "http://example.org/chain",
                "target": "http://example.org/chain",
                "element": elements
            }]
        })
    }

    async fn body_bytes(response: axum::response::Response) -> Vec<u8> {
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec()
    }

    /// A closure of 1,770 targets is the same JSON, byte for byte, as the
    /// JSON tree of the answer serialized in one piece.
    #[tokio::test]
    async fn closure_json_answer_matches_the_json_tree() {
        let len = 60;
        let (app, body) = chain_app(len).await;
        let resp = post_json(app, "/ConceptMap/$closure", body).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json"
        );
        let bytes = body_bytes(resp).await;
        let expected = chain_answer(len);
        let answer: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(answer, expected);
        assert_eq!(bytes, serde_json::to_vec(&expected).unwrap());
    }

    /// The XML form is the one the JSON tree converts to.
    #[tokio::test]
    async fn closure_xml_answer_matches_the_json_tree() {
        let len = 60;
        let (app, body) = chain_app(len).await;
        let resp = post_json(app, "/ConceptMap/$closure?_format=xml", body).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/fhir+xml; charset=utf-8"
        );
        let xml = String::from_utf8(body_bytes(resp).await).unwrap();
        assert_eq!(xml, json_to_fhir_xml(&chain_answer(len)));
    }

    /// Both forms agree with the JSON tree when a name, a system and a code
    /// need escaping, and when a code is narrower than nothing.
    #[test]
    fn closure_answer_escapes_like_the_json_tree() {
        let system = "http://example.org/cs?a=1&b=<2>";
        let group = ClosureGroup::new(
            system.to_string(),
            ["a\"b", "c'd", "plain", "e\\f"].map(String::from).to_vec(),
            vec![vec![1, 2], vec![], vec![3], vec![]],
        );
        let concept_map = ClosureConceptMap::new("n<&>\"'", 7, vec![group]);
        let expected = json!({
            "resourceType": "ConceptMap",
            "version": "7",
            "name": "n<&>\"'",
            "status": "active",
            "group": [{
                "source": system,
                "target": system,
                "element": [
                    {"code": "a\"b", "target": [target("c'd"), target("plain")]},
                    {"code": "plain", "target": [target("e\\f")]}
                ]
            }]
        });

        assert_eq!(concept_map.target_count(), 3);
        assert_eq!(
            closure_json(&concept_map).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
        assert_eq!(closure_xml(&concept_map), json_to_fhir_xml(&expected));
    }

    /// Without entries the ConceptMap has no `group` in either form: an empty
    /// array is not valid FHIR JSON.
    #[test]
    fn closure_answer_without_entries_has_no_group() {
        let concept_map = ClosureConceptMap::new("t", 0, Vec::new());
        let expected = json!({
            "resourceType": "ConceptMap",
            "version": "0",
            "name": "t",
            "status": "active"
        });
        assert_eq!(
            closure_json(&concept_map).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
        assert_eq!(closure_xml(&concept_map), json_to_fhir_xml(&expected));
    }

    /// While every slot is taken a request is refused as busy once its wait
    /// is over, and served again when a slot is free.
    #[tokio::test]
    async fn closure_is_refused_while_every_slot_is_taken() {
        let state = AppState::new(SqliteTerminologyBackend::in_memory().unwrap())
            .with_closure_slots(1, Duration::from_millis(20));
        let app = router(state.clone());

        let held = state.closure_slots().acquire().await.unwrap();
        let resp = post_json(app.clone(), "/ConceptMap/$closure", closure_of([])).await;
        assert_eq!(resp.status(), 503);
        assert_eq!(
            resp.headers()
                .get(header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok()),
            Some("5")
        );
        let json = body_json(resp).await;
        assert_eq!(json["resourceType"], "OperationOutcome", "{json}");
        assert_eq!(json["issue"][0]["code"], "throttled", "{json}");

        drop(held);
        let resp = post_json(app, "/ConceptMap/$closure", closure_of([])).await;
        assert_eq!(resp.status(), 200);
    }

    /// A request refused for its size does not take a slot.
    #[tokio::test]
    async fn closure_refused_for_its_size_does_not_wait_for_a_slot() {
        let state = AppState::new(SqliteTerminologyBackend::in_memory().unwrap())
            .with_closure_slots(1, Duration::from_secs(3600));
        let app = router(state.clone());

        let _held = state.closure_slots().acquire().await.unwrap();
        let body = closure_of((0..=MAX_CLOSURE_CONCEPTS).map(|i| format!("X{i}")));
        let resp = post_json(app, "/ConceptMap/$closure", body).await;
        assert_eq!(resp.status(), 422);
    }

    /// A code sent twice is one element with its targets listed once.
    #[tokio::test]
    async fn closure_repeated_codes_are_paired_once() {
        let codes = ["A", "C", "A", "C"].map(String::from);
        let app = initialised(make_app()).await;
        let resp = post_json(app, "/ConceptMap/$closure", closure_of(codes)).await;
        let json = body_json(resp).await;
        assert_eq!(
            json["group"][0]["element"],
            json!([{"code": "C", "target": [target("A")]}])
        );
    }
}

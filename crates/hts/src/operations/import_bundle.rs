//! `POST /import` — FHIR Bundle import endpoint.
//!
//! Accepts a FHIR Bundle as `application/fhir+json` and imports all contained
//! `CodeSystem`, `ValueSet`, and `ConceptMap` resources into the terminology store.
//! Returns an [`ImportResponse`] JSON object with counts of imported resources
//! and any non-fatal errors.

use axum::{
    Json,
    body::Bytes,
    extract::{RawQuery, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use helios_persistence::tenant::TenantContext;
use serde::Serialize;

use crate::error::{HtsError, SERVER_FAULT_MESSAGE};
use crate::import::{BundleImportBackend, ClosureRebuild};
use crate::operations::params::parse_query_string;
use crate::state::AppState;
use crate::traits::TerminologyBackend;

/// Whether boolean query flag `name` is set to `true` on the request.
///
/// Parsed from the raw query string like every other HTS handler, so an
/// unrecognised value is ignored rather than turned into a framework 400.
fn query_flag(raw_query: Option<&str>, name: &str) -> bool {
    parse_query_string(raw_query.unwrap_or(""))
        .iter()
        .any(|(k, v)| k == name && v.eq_ignore_ascii_case("true"))
}

/// Response body returned by `POST /import`.
#[derive(Debug, Serialize)]
pub struct ImportResponse {
    /// Number of `CodeSystem` resources successfully imported.
    pub code_systems: u32,
    /// Number of `ValueSet` resources successfully imported.
    pub value_sets: u32,
    /// Number of `ConceptMap` resources successfully imported.
    pub concept_maps: u32,
    /// Total number of concept rows inserted.
    pub concepts: u32,
    /// Number of code systems whose concept closure was rebuilt. Only ever
    /// non-zero when the request passed `finalize=true`.
    #[serde(skip_serializing_if = "is_zero")]
    pub closures_rebuilt: usize,
    /// `"pending"` when `finalize=true` was passed but the closure rebuild
    /// outlasted [`AppState::import_finalize_wait`]. It carries on in the
    /// background; poll by re-sending `finalize=true` (an empty Bundle is
    /// fine) until the response no longer says `pending`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closures_rebuild: Option<&'static str>,
    /// `url|version` of the code systems whose closure was refused for its
    /// size before this `finalize=true` request and that were not written
    /// since. Not an error of this import, but requests that need their
    /// closure are still refused. After a `"pending"` answer, a refusal by
    /// that rebuild is listed here.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub closures_still_refused: Vec<String>,
    /// Non-fatal errors encountered during import (malformed resources, missing
    /// required fields, refused or failed writes). The status is 207 when this
    /// is non-empty. An entry for a server fault names the resource and
    /// carries [`SERVER_FAULT_MESSAGE`]; the detail is in the server log.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// What became of the closure rebuild a `finalize=true` request asked for.
enum FinalizeOutcome {
    /// Finished within the wait, maybe with code systems it refused.
    Done(ClosureRebuild),
    /// Still running in the background.
    Pending,
    /// The rebuild returned an error (or its task panicked). Carries the text
    /// for the response; the detail of a server fault is in the log.
    Failed(String),
}

/// Run [`BundleImportBackend::rebuild_closures`] on a detached task and
/// wait up to [`AppState::import_finalize_wait`] for it.
///
/// The rebuild is not awaited in the handler directly because, for a
/// SNOMED-sized system, it can outlast the router's 30 s request timeout. The
/// timeout (or a client disconnect) drops the handler future; on PostgreSQL that
/// rolled back the per-system closure transaction, leaving the system with no
/// closure at all (issue #2127). A spawned task is not cancelled with the
/// request, so the rebuild always runs to completion and clears the handler
/// caches itself, whether or not anyone is still waiting for it.
async fn finalize_closures<B>(state: &AppState<B>) -> FinalizeOutcome
where
    B: TerminologyBackend + BundleImportBackend + Clone + 'static,
{
    let task_state = state.clone();
    let task = tokio::spawn(async move {
        // One rebuild at a time; a concurrent finalize waits here, then finds
        // nothing left to rebuild.
        let _guard = task_state.closure_rebuild_lock.lock().await;
        let result = task_state.backend.rebuild_closures().await;
        match &result {
            // Anything answered while the rebuild ran was computed without the
            // closure. The backend's own `invalidate_caches` does not reach
            // these handler caches.
            Ok(closures) if !closures.changed_answers() => {}
            Ok(_) => task_state.clear_expand_cache(),
            Err(e) => {
                // Other systems may have been rebuilt before the failure.
                task_state.clear_expand_cache();
                tracing::error!(error = %e, "concept closure rebuild failed");
            }
        }
        result
    });

    match tokio::time::timeout(state.import_finalize_wait, task).await {
        Ok(Ok(Ok(closures))) => FinalizeOutcome::Done(closures),
        // The task logged the error above.
        Ok(Ok(Err(e))) if e.is_server_fault() => {
            FinalizeOutcome::Failed(SERVER_FAULT_MESSAGE.to_string())
        }
        Ok(Ok(Err(e))) => FinalizeOutcome::Failed(e.to_string()),
        Ok(Err(join)) => {
            tracing::error!(error = %join, "concept closure rebuild task failed");
            FinalizeOutcome::Failed(SERVER_FAULT_MESSAGE.to_string())
        }
        Err(_) => {
            tracing::info!(
                wait_secs = state.import_finalize_wait.as_secs_f64(),
                "concept closure rebuild still running; answering 202 and finishing in the background"
            );
            FinalizeOutcome::Pending
        }
    }
}

/// Handler for `POST /import`.
///
/// Reads the raw request body as a FHIR Bundle (JSON) and delegates to the
/// backend's [`BundleImportBackend::import_bundle`] implementation.
///
/// # Responses
///
/// | Status | Condition |
/// |--------|-----------|
/// | 200 OK | Import ran; check `errors` field for non-fatal issues |
/// | 202 Accepted | Import ran; the `finalize=true` closure rebuild is still running in the background (`closures_rebuild: "pending"`) |
/// | 207 Multi-Status | Import ran with non-fatal errors, listed in `errors` |
/// | 400 Bad Request | Body is not valid JSON or not a FHIR Bundle |
/// | 422 Unprocessable Entity | A code system's hierarchy is too large to index; nothing was imported |
/// | 500 Internal Server Error | Storage or task failure |
pub async fn import_handler<B>(
    State(state): State<AppState<B>>,
    RawQuery(raw): RawQuery,
    body: Bytes,
) -> Response
where
    B: TerminologyBackend + BundleImportBackend + Clone + 'static,
{
    let ctx = TenantContext::system();
    // `defer_closure=true` marks a non-final chunk of a chunked load: a system
    // that already holds concepts keeps an empty closure instead of paying an
    // O(n) rebuild per chunk. `finalize=true` on the last chunk then rebuilds
    // every closure left missing — see
    // [`BundleImportBackend::rebuild_closures`]. Without either flag
    // the import rebuilds the closure of every code system it writes, so a
    // plain (re-)import never leaves `$subsumes` / `is-a` stale (#2128).
    // `finalize` implies deferral for its own write: the finalize step below
    // rebuilds that system anyway, and does so once, counted in
    // `closures_rebuilt`.
    let finalize = query_flag(raw.as_deref(), "finalize");
    let defer_closure = finalize || query_flag(raw.as_deref(), "defer_closure");

    let imported = if defer_closure {
        state.backend.import_bundle_deferred(&ctx, &body).await
    } else {
        state.backend.import_bundle(&ctx, &body).await
    };
    match imported {
        Ok(stats) => {
            // Invalidate cached expansions — newly imported terminology may
            // change which codes belong to a ValueSet.
            state.clear_expand_cache();

            let mut errors = stats.client_errors();
            let mut closures_rebuilt = 0usize;
            let mut closures_rebuild = None;
            let mut closures_still_refused = Vec::new();
            if finalize {
                match finalize_closures(&state).await {
                    // The concepts are stored either way. A refusal or a
                    // failure is surfaced in `errors` so the caller does not
                    // assume that everything succeeded.
                    FinalizeOutcome::Done(closures) => {
                        if let Some(refusal) = closures.refusal() {
                            let refusal = HtsError::TooCostly(refusal);
                            errors.push(format!("Closure rebuild failed: {refusal}"));
                        }
                        closures_rebuilt = closures.rebuilt;
                        closures_still_refused = closures.still_refused;
                    }
                    FinalizeOutcome::Pending => closures_rebuild = Some("pending"),
                    FinalizeOutcome::Failed(e) => {
                        errors.push(format!("Closure rebuild failed: {e}"))
                    }
                }
            }

            // Return 207 Multi-Status when non-fatal errors were encountered so
            // callers can distinguish a clean import from a partial one, and
            // 202 Accepted when the closure rebuild is still running.
            let status = if !errors.is_empty() {
                StatusCode::MULTI_STATUS
            } else if closures_rebuild.is_some() {
                StatusCode::ACCEPTED
            } else {
                StatusCode::OK
            };
            let response = ImportResponse {
                code_systems: stats.code_systems,
                value_sets: stats.value_sets,
                concept_maps: stats.concept_maps,
                concepts: stats.concepts,
                closures_rebuilt,
                closures_rebuild,
                closures_still_refused,
                errors,
            };
            (status, Json(response)).into_response()
        }
        Err(e) => e.into_response(),
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use helios_persistence::tenant::TenantContext;
    use std::time::Duration;
    use tower::ServiceExt;

    use crate::backends::sqlite::SqliteTerminologyBackend;
    use crate::config::HtsConfig;
    use crate::error::SERVER_FAULT_MESSAGE;
    use crate::import::BundleImportBackend;
    use crate::server::create_app;
    use crate::state::AppState;

    fn app() -> axum::Router {
        let backend =
            SqliteTerminologyBackend::in_memory().expect("in-memory backend should initialise");
        let state = AppState::new(backend);
        create_app(&HtsConfig::default(), state)
    }

    fn minimal_bundle() -> &'static str {
        r#"{
          "resourceType": "Bundle",
          "type": "collection",
          "entry": [
            {
              "resource": {
                "resourceType": "CodeSystem",
                "id": "cs-handler",
                "url": "http://example.org/handler-cs",
                "version": "1.0",
                "name": "HandlerCS",
                "status": "active",
                "content": "complete",
                "concept": [
                  { "code": "X", "display": "Concept X" }
                ]
              }
            }
          ]
        }"#
    }

    #[tokio::test]
    async fn import_returns_200_with_stats() {
        let app = app();

        let req = Request::builder()
            .method("POST")
            .uri("/import")
            .header("content-type", "application/fhir+json")
            .body(Body::from(minimal_bundle()))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["code_systems"], 1);
        assert_eq!(json["concepts"], 1);
    }

    #[tokio::test]
    async fn import_non_bundle_returns_400() {
        let app = app();

        let req = Request::builder()
            .method("POST")
            .uri("/import")
            .header("content-type", "application/fhir+json")
            .body(Body::from(r#"{"resourceType":"Patient","id":"p1"}"#))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 400);
    }

    const SYS: &str = "http://example.org/chunked-cs";

    /// What a chunked importer sends to poll a pending finalize.
    const EMPTY_BUNDLE: &str = r#"{"resourceType":"Bundle","type":"collection"}"#;

    async fn post_status(app: &axum::Router, uri: &str, body: String) -> StatusCode {
        post(app, uri, body).await.0
    }

    /// POST and return the status plus the JSON body.
    async fn post(app: &axum::Router, uri: &str, body: String) -> (StatusCode, serde_json::Value) {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/fhir+json")
            .body(Body::from(body))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    async fn subsumes(app: &axum::Router, a: &str, b: &str) -> String {
        let uri = format!("/CodeSystem/$subsumes?system={SYS}&codeA={a}&codeB={b}",);
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        json["parameter"]
            .as_array()
            .and_then(|ps| {
                ps.iter()
                    .find(|p| p["name"] == "outcome")
                    .and_then(|p| p["valueCode"].as_str())
            })
            .unwrap_or("<none>")
            .to_string()
    }

    fn chunk(concepts: &str) -> String {
        format!(
            r#"{{"resourceType":"Bundle","type":"collection","entry":[{{"resource":{{
                 "resourceType":"CodeSystem","id":"chunked-cs","url":"{SYS}",
                 "version":"1.0","name":"ChunkedCS","status":"active",
                 "content":"complete","hierarchyMeaning":"is-a",
                 "property":[{{"code":"parent","uri":"http://hl7.org/fhir/concept-properties#parent","type":"code"}}],
                 "concept":[{concepts}]
               }}}}]}}"#
        )
    }

    /// Import [`SYS`] in three `defer_closure=true` chunks the way a bulk
    /// loader does, leaving it with hierarchy edges (`A` > `A.0`, `A` > `A.1`)
    /// and a stale closure.
    ///
    /// A deferred batch only rebuilds the closure when it found the system
    /// with *zero* concepts. So chunk 2 builds the closure and chunk 3 keeps
    /// it, marked stale: the pair chunk 2 closed over still answers
    /// `subsumes`, the pair chunk 3 added answers `not-subsumed` until
    /// `finalize=true`.
    async fn chunked_import_without_closure(app: &axum::Router) {
        const DEFER: &str = "/import?defer_closure=true";

        // Chunk 1: metadata only, no concepts and so no hierarchy to close over.
        assert_eq!(post_status(app, DEFER, chunk("")).await, StatusCode::OK);
        // Chunk 2: the parent plus one child. This batch does build the closure.
        assert_eq!(
            post_status(
                app,
                DEFER,
                chunk(
                    r#"{"code":"A","display":"A"},
                       {"code":"A.0","display":"A zero","property":[{"code":"parent","valueCode":"A"}]}"#
                )
            )
            .await,
            StatusCode::OK
        );
        // Chunk 3: another child. The system is no longer empty, so this batch
        // deletes the closure and skips the rebuild.
        assert_eq!(
            post_status(
                app,
                DEFER,
                chunk(
                    r#"{"code":"A.1","display":"A one","property":[{"code":"parent","valueCode":"A"}]}"#
                )
            )
            .await,
            StatusCode::OK
        );

        assert_eq!(
            subsumes(app, "A", "A.0").await,
            "subsumes",
            "the closure chunk 2 built is kept while the load is in flight"
        );
        assert_eq!(
            subsumes(app, "A", "A.1").await,
            "not-subsumed",
            "the kept closure does not cover the concept chunk 3 added"
        );
    }

    /// A deferred chunked import leaves `concept_closure` empty, and `finalize=true`
    /// rebuilds it. Reproduced against `$subsumes` rather than the table so the
    /// assertion is about behaviour.
    #[tokio::test]
    async fn finalize_rebuilds_closure_dropped_by_a_chunked_import() {
        let app = app();
        chunked_import_without_closure(&app).await;

        // Finalizing rebuilds it, and reports that it did.
        let (status, json) = post(&app, "/import?finalize=true", chunk("")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["closures_rebuilt"], 1);
        assert!(json.get("closures_rebuild").is_none(), "{json}");

        assert_eq!(subsumes(&app, "A", "A.0").await, "subsumes");
        assert_eq!(subsumes(&app, "A", "A.1").await, "subsumes");
    }

    /// Issue #2127: a rebuild that outlasts the finalize wait is answered with
    /// `202` + `closures_rebuild: "pending"`, keeps running after the response,
    /// and clears the caches it went stale under when it finishes.
    ///
    /// The rebuild is held back by taking `closure_rebuild_lock` in the test,
    /// standing in for a SNOMED-sized closure build. Before the fix the rebuild
    /// was awaited inline, so the 30 s request timeout dropped it mid-flight
    /// (rolling the transaction back on PostgreSQL).
    #[tokio::test]
    async fn slow_finalize_answers_202_and_finishes_in_the_background() {
        let backend =
            SqliteTerminologyBackend::in_memory().expect("in-memory backend should initialise");
        let state = AppState::new(backend).with_import_finalize_wait(Duration::from_millis(50));
        let lock = state.closure_rebuild_lock.clone();
        let app = create_app(&HtsConfig::default(), state);
        chunked_import_without_closure(&app).await;

        let guard = lock.lock().await;
        let (status, json) = post(&app, "/import?finalize=true", chunk("")).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{json}");
        assert_eq!(json["closures_rebuild"], "pending");
        assert!(json.get("closures_rebuilt").is_none(), "{json}");

        // Answered (and cached) while the rebuild is still blocked: the kept
        // closure covers A.0 but not the concept the last chunk added.
        assert_eq!(subsumes(&app, "A", "A.0").await, "subsumes");
        assert_eq!(subsumes(&app, "A", "A.1").await, "not-subsumed");

        // Release the rebuild; no request is waiting on it any more. The stale
        // `not-subsumed` above sits in the backend's subsumes cache, so this
        // only flips once the background rebuild has finished and evicted it.
        drop(guard);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while subsumes(&app, "A", "A.1").await != "subsumes" {
            assert!(
                tokio::time::Instant::now() < deadline,
                "background closure rebuild never finished"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(subsumes(&app, "A", "A.0").await, "subsumes");

        // Polling with an empty Bundle: nothing left to rebuild, so a plain 200.
        let (status, json) = post(&app, "/import?finalize=true", EMPTY_BUNDLE.into()).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert!(json.get("closures_rebuild").is_none(), "{json}");
        assert!(json.get("closures_rebuilt").is_none(), "{json}");
    }

    /// Without `defer_closure`, every chunk — and every re-import of the same
    /// bundle — leaves the closure current, with no `finalize` needed (#2128).
    #[tokio::test]
    async fn plain_chunked_import_and_reimport_keep_closure_current() {
        let app = app();
        let parent_and_child = chunk(
            r#"{"code":"A","display":"A"},
               {"code":"A.0","display":"A zero","property":[{"code":"parent","valueCode":"A"}]}"#,
        );

        assert_eq!(
            post_status(&app, "/import", chunk("")).await,
            StatusCode::OK
        );
        assert_eq!(
            post_status(&app, "/import", parent_and_child.clone()).await,
            StatusCode::OK
        );
        assert_eq!(
            post_status(
                &app,
                "/import",
                chunk(
                    r#"{"code":"A.1","display":"A one","property":[{"code":"parent","valueCode":"A"}]}"#
                )
            )
            .await,
            StatusCode::OK
        );
        assert_eq!(subsumes(&app, "A", "A.0").await, "subsumes");
        assert_eq!(subsumes(&app, "A", "A.1").await, "subsumes");

        assert_eq!(
            post_status(&app, "/import", parent_and_child).await,
            StatusCode::OK
        );
        assert_eq!(subsumes(&app, "A", "A.0").await, "subsumes");
    }

    /// Text the broken store puts in its driver errors.
    const DRIVER_TEXT: &str = "driver detail 3646";

    /// An in-memory backend and the app serving it.
    fn backend_and_app() -> (SqliteTerminologyBackend, axum::Router) {
        let backend =
            SqliteTerminologyBackend::in_memory().expect("in-memory backend should initialise");
        let app = create_app(&HtsConfig::default(), AppState::new(backend.clone()));
        (backend, app)
    }

    /// A code system whose closure is refused is not half imported: the bundle
    /// is a 422 that names it, and what was stored before stays.
    #[tokio::test]
    async fn a_hierarchy_over_the_closure_limit_refuses_the_bundle() {
        let chain = |codes: &[&str]| {
            let concept = codes.iter().rev().fold(
                serde_json::json!([]),
                |below, code| serde_json::json!([{"code": code, "concept": below}]),
            );
            serde_json::json!({"resourceType": "Bundle", "type": "collection", "entry": [
                {"resource": {"resourceType": "CodeSystem", "url": "http://x/chain",
                  "status": "active", "content": "complete", "concept": concept}}
            ]})
            .to_string()
        };
        let backend = SqliteTerminologyBackend::in_memory()
            .unwrap()
            .with_max_closure_rows(5);
        let app = create_app(&HtsConfig::default(), AppState::new(backend.clone()));
        let rows = |table: &str| -> i64 {
            let sql = format!("SELECT COUNT(*) FROM {table}");
            let conn = backend.pool().get().unwrap();
            conn.query_row(&sql, [], |row| row.get(0)).unwrap()
        };

        let (status, json) = post(&app, "/import", chain(&["a", "b"])).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let (status, json) = post(&app, "/import", chain(&["a", "b", "c"])).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{json}");
        assert_eq!(json["issue"][0]["code"], "too-costly", "{json}");
        assert!(json.to_string().contains("http://x/chain"), "{json}");
        assert_eq!((rows("concepts"), rows("concept_closure")), (2, 3));

        // The last chunk of a deferred load is stored, and the finalize says
        // that its hierarchy is not indexed.
        let last = chain(&["a", "b", "c"]);
        let (status, json) = post(&app, "/import?finalize=true", last).await;
        assert_eq!(status, StatusCode::MULTI_STATUS, "{json}");
        let error = json["errors"][0].as_str().unwrap();
        assert!(error.contains("http://x/chain"), "{error}");
        // A later one with nothing new only mentions it.
        let (status, json) = post(&app, "/import?finalize=true", EMPTY_BUNDLE.into()).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(
            json["closures_still_refused"],
            serde_json::json!(["http://x/chain"])
        );
    }

    /// While the closure of a code system is refused, every request that reads
    /// it is a 422 that names the system, also one answered before; one that
    /// walks the hierarchy itself keeps answering. Building the closure later,
    /// or replacing or deleting the system, ends the refusals.
    #[tokio::test]
    async fn requests_that_need_a_refused_closure_are_refused() {
        const CHAIN: &str = "http://x/chain";
        let code_system = |url: &str, concept: serde_json::Value| {
            serde_json::json!({"resource": {"resourceType": "CodeSystem", "url": url,
                "version": "1", "status": "active", "content": "complete", "concept": concept}})
        };
        let value_set = |name: &str, compose: serde_json::Value| {
            serde_json::json!({"resource": {"resourceType": "ValueSet",
                "url": format!("http://x/{name}"), "status": "active", "compose": compose}})
        };
        let bundle = |entry: serde_json::Value| {
            serde_json::json!({"resourceType": "Bundle", "type": "collection", "entry": entry})
                .to_string()
        };
        let hierarchy = |op: &str, code: &str| {
            serde_json::json!({"system": CHAIN,
                "filter": [{"property": "concept", "op": op, "value": code}]})
        };
        let chain = serde_json::json!([{"code": "a", "concept": [{"code": "b", "concept": [
            {"code": "c", "property": [{"code": "kind", "valueString": "leaf"}]}
        ]}]}]);
        let backend = SqliteTerminologyBackend::in_memory()
            .unwrap()
            .with_max_closure_rows(5);
        let app = create_app(&HtsConfig::default(), AppState::new(backend.clone()));
        let first = bundle(serde_json::json!([
            code_system(
                CHAIN,
                serde_json::json!([{"code": "a", "concept": [{"code": "b"}]}])
            ),
            code_system("http://x/other", serde_json::json!([{"code": "z"}])),
            value_set(
                "above",
                serde_json::json!({"include": [hierarchy("generalizes", "b")]})
            ),
            // Holds no concept of the chain, so only the exclude ties it to it.
            value_set(
                "without",
                serde_json::json!({
                    "include": [{"system": "http://x/other"}],
                    "exclude": [hierarchy("generalizes", "b")]
                })
            ),
        ]));
        assert_eq!(post_status(&app, "/import", first).await, StatusCode::OK);

        let mut requests: Vec<(String, Option<String>)> = [
            "/CodeSystem/$subsumes?system=http://x/chain&codeA=a&codeB=b",
            "/CodeSystem/$subsumes?system=http://x/chain&codeA=b&codeB=a",
            "/ValueSet/$expand?url=http://x/chain%3Ffhir_vs%3Disa/a",
            "/ValueSet/$expand?url=http://x/chain%3Ffhir_vs%3Disa/a&count=1",
            "/ValueSet/$expand?url=http://x/chain%3Ffhir_vs%3Disa/a&filter=b",
            "/ValueSet/$validate-code?url=http://x/chain%3Ffhir_vs%3Disa/a&system=http://x/chain&code=b",
            "/ValueSet/$expand?url=http://x/above",
            "/ValueSet/$expand?url=http://x/above&count=1",
            "/ValueSet/$validate-code?url=http://x/above&system=http://x/chain&code=b",
            "/ValueSet/$expand?url=http://x/without",
            "/ValueSet/$validate-code?url=http://x/without&system=http://x/other&code=z",
        ]
        .map(|uri| (uri.to_owned(), None))
        .into();
        let expand = |include: serde_json::Value| {
            let body = serde_json::json!({"resourceType": "Parameters", "parameter": [
                {"name": "valueSet", "resource": {"resourceType": "ValueSet",
                    "status": "active", "compose": {"include": [include]}}}
            ]});
            ("/ValueSet/$expand".to_owned(), Some(body.to_string()))
        };
        // With a property to start from, the closure decides what stays.
        let leaf = |op: &str, code: &str| {
            let mut include = hierarchy(op, code);
            let kind = serde_json::json!({"property": "kind", "op": "=", "value": "leaf"});
            include["filter"].as_array_mut().unwrap().push(kind);
            expand(include)
        };
        requests.extend([
            expand(hierarchy("generalizes", "b")),
            leaf("is-a", "a"),
            leaf("generalizes", "c"),
        ]);

        // One flat page of a single filter is read straight from the closure.
        let page = serde_json::json!({"resourceType": "Parameters", "parameter": [
            {"name": "valueSet", "resource": {"resourceType": "ValueSet",
                "status": "active", "compose": {"include": [hierarchy("is-a", "a")]}}},
            {"name": "excludeNested", "valueBoolean": true},
            {"name": "count", "valueInteger": 1}
        ]});
        requests.push(("/ValueSet/$expand".into(), Some(page.to_string())));

        let answer = async |(uri, body): &(String, Option<String>)| match body {
            Some(body) => post(&app, uri, body.clone()).await,
            None => {
                let req = Request::get(uri).body(Body::empty()).unwrap();
                let resp = app.clone().oneshot(req).await.unwrap();
                let status = resp.status();
                let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await;
                (status, serde_json::from_slice(&body.unwrap()).unwrap())
            }
        };
        let all_answer = async |when: &str| {
            for request in &requests {
                let (status, json) = answer(request).await;
                assert_eq!(status, StatusCode::OK, "{when}: {request:?}: {json}");
            }
        };
        let all_refused = async || {
            for request in &requests {
                let (status, json) = answer(request).await;
                assert_eq!(
                    status,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "{request:?}: {json}"
                );
                assert_eq!(
                    json["issue"][0]["code"], "too-costly",
                    "{request:?}: {json}"
                );
                let text = json["issue"][0]["diagnostics"].as_str().unwrap();
                assert!(text.contains("'http://x/chain|1'"), "{request:?}: {text}");
            }
        };
        let load = async |concept: &serde_json::Value| {
            let last = bundle(serde_json::json!([code_system(CHAIN, concept.clone())]));
            post_status(&app, "/import?finalize=true", last).await
        };

        all_answer("small enough").await;
        let chunk = bundle(serde_json::json!([code_system(CHAIN, chain.clone())]));
        let (status, _) = post(&app, "/import?defer_closure=true", chunk.clone()).await;
        assert_eq!(status, StatusCode::OK);
        // Answered from the closure of the first load, and kept in the caches.
        all_answer("before the finalize").await;
        let finalize = post(&app, "/import?finalize=true", EMPTY_BUNDLE.into()).await;
        assert_eq!(finalize.0, StatusCode::MULTI_STATUS);
        all_refused().await;
        for (op, codes) in [("is-a", 3), ("descendent-of", 2), ("is-not-a", 0)] {
            let (status, json) = answer(&expand(hierarchy(op, "a"))).await;
            assert_eq!(status, StatusCode::OK, "{op}: {json}");
            assert_eq!(json["expansion"]["total"], codes, "{op}: {json}");
        }
        // The rest of the code system, and other ones, still answer.
        for uri in [
            "/CodeSystem/$lookup?system=http://x/chain&code=c",
            "/ValueSet/$expand?url=http://x/chain%3Ffhir_vs",
            "/CodeSystem/$subsumes?system=http://x/chain&codeA=c&codeB=c",
        ] {
            let (status, json) = answer(&(uri.to_owned(), None)).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {json}");
        }
        // Another chunk does not lift the refusal; the build does.
        let (status, _) = post(&app, "/import?defer_closure=true", chunk).await;
        assert_eq!(status, StatusCode::OK);
        all_refused().await;
        let larger = backend.clone().with_max_closure_rows(6);
        assert_eq!(larger.rebuild_missing_closures().await.unwrap(), 1);
        all_answer("closure built").await;
        let (_, json) = answer(&requests[0]).await;
        assert!(json.to_string().contains("\"subsumes\""), "{json}");

        let deeper = serde_json::json!([{"code": "c", "concept": [{"code": "d"}],
            "property": [{"code": "kind", "valueString": "leaf"}]}]);
        assert_eq!(load(&deeper).await, StatusCode::MULTI_STATUS);
        all_refused().await;
        // The same concepts without a hierarchy: there is nothing to build.
        let flat = ["a", "b", "c", "d"].map(|code| serde_json::json!({"code": code}));
        let flat = bundle(serde_json::json!([code_system(
            CHAIN,
            flat.as_slice().into()
        )]));
        assert_eq!(post_status(&app, "/import", flat).await, StatusCode::OK);
        all_answer("no hierarchy").await;

        assert_eq!(load(&chain).await, StatusCode::MULTI_STATUS);
        all_refused().await;
        let marked = || -> i64 {
            let conn = backend.pool().get().unwrap();
            let sql = "SELECT COUNT(*) FROM concept_closure_refused";
            conn.query_row(sql, [], |row| row.get(0)).unwrap()
        };
        assert_eq!(marked(), 1);
        {
            let conn = backend.pool().get().unwrap();
            let sql = "SELECT COALESCE(json_extract(resource_json, '$.id'), id)
                       FROM code_systems WHERE url = ?1";
            let id: String = conn.query_row(sql, [CHAIN], |row| row.get(0)).unwrap();
            crate::import::fhir_bundle::delete_code_system(&conn, &id).unwrap();
        }
        assert_eq!(marked(), 0);
    }

    /// `hts import` is another process on the same database file: what it
    /// refuses or builds counts for the very next request of a running server
    /// that reads the closure. (`$validate-code` keeps its answers in a cache
    /// that no other process can flush, so each round asks about another code.)
    #[tokio::test]
    async fn a_refusal_written_by_another_process_is_seen_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hts.db");
        let open = || SqliteTerminologyBackend::new(path.to_str().unwrap()).unwrap();
        let server = open();
        let app = create_app(&HtsConfig::default(), AppState::new(server));
        // Its own pool and caches: only the file is shared.
        let importer = open();
        let status = async |uri: &str| {
            let req = Request::get(uri).body(Body::empty()).unwrap();
            app.clone().oneshot(req).await.unwrap().status()
        };
        let subsumes = "/CodeSystem/$subsumes?system=http://x/chain&codeA=a&codeB=c";
        let member = |code: &str| {
            format!(
                "/ValueSet/$validate-code?url=http://x/chain%3Ffhir_vs%3Disa/a\
                 &system=http://x/chain&code={code}"
            )
        };
        let chain = serde_json::json!({"resourceType": "Bundle", "type": "collection", "entry": [
            {"resource": {"resourceType": "CodeSystem", "url": "http://x/chain",
              "status": "active", "content": "complete", "concept": [
                {"code": "a", "concept": [{"code": "b", "concept": [{"code": "c"}]}]}]}}
        ]});
        let (loaded, json) = post(&app, "/import", chain.to_string()).await;
        assert_eq!(loaded, StatusCode::OK, "{json}");

        for code in ["b", "c"] {
            let member = member(code);
            assert_eq!(status(subsumes).await, StatusCode::OK);
            importer
                .pool()
                .get()
                .unwrap()
                .execute_batch(
                    "INSERT INTO concept_closure_stale (system_id)
                     SELECT id FROM code_systems WHERE url = 'http://x/chain'",
                )
                .unwrap();
            let limited = importer.clone().with_max_closure_rows(5);
            limited.rebuild_missing_closures().await.unwrap_err();
            for uri in [subsumes, &member] {
                assert_eq!(status(uri).await, StatusCode::UNPROCESSABLE_ENTITY, "{uri}");
            }

            let larger = importer.clone().with_max_closure_rows(6);
            assert_eq!(larger.rebuild_missing_closures().await.unwrap(), 1);
            for uri in [subsumes, &member] {
                assert_eq!(status(uri).await, StatusCode::OK, "{uri}");
            }
        }
    }

    /// Make every concept insert fail with [`DRIVER_TEXT`].
    fn break_concept_writes(backend: &SqliteTerminologyBackend) {
        backend
            .pool()
            .get()
            .unwrap()
            .execute_batch(&format!(
                "CREATE TRIGGER fail_concept_insert BEFORE INSERT ON concepts
                 BEGIN SELECT RAISE(ABORT, '{DRIVER_TEXT}'); END;"
            ))
            .unwrap();
    }

    /// A storage fault on one resource is listed with the fixed sentence, not
    /// with the driver's text (#3646).
    #[tokio::test]
    async fn storage_fault_entry_names_the_resource_without_driver_text() {
        let (backend, app) = backend_and_app();
        break_concept_writes(&backend);

        let (status, json) = post(&app, "/import", minimal_bundle().into()).await;
        assert_eq!(status, StatusCode::MULTI_STATUS, "{json}");
        assert_eq!(
            json["errors"],
            serde_json::json!([format!(
                "CodeSystem 'http://example.org/handler-cs' import failed: {SERVER_FAULT_MESSAGE}"
            )])
        );
        let text = json.to_string();
        assert!(!text.contains(DRIVER_TEXT), "{text}");
        assert!(!text.contains("Storage error"), "{text}");
    }

    /// The importers behind `hts import` read `ImportStats::errors`, which
    /// keeps the full text.
    #[tokio::test]
    async fn storage_fault_keeps_its_text_in_the_import_stats() {
        let (backend, _app) = backend_and_app();
        break_concept_writes(&backend);

        let stats = backend
            .import_bundle(&TenantContext::system(), minimal_bundle().as_bytes())
            .await
            .unwrap();
        assert_eq!(
            stats.errors,
            [format!(
                "CodeSystem 'http://example.org/handler-cs' import failed: \
                 Storage error: {DRIVER_TEXT}"
            )]
        );
        assert_eq!(
            stats.client_errors(),
            [format!(
                "CodeSystem 'http://example.org/handler-cs' import failed: {SERVER_FAULT_MESSAGE}"
            )]
        );
    }

    /// A refusal the caller can act on keeps its own text.
    #[tokio::test]
    async fn client_caused_failure_keeps_its_text() {
        let (backend, app) = backend_and_app();
        // Stored as owned by its publisher, so an unattributed import of the
        // same canonical is refused.
        let stats = backend
            .import_native_bundle(&TenantContext::system(), minimal_bundle().as_bytes(), false)
            .await
            .unwrap();
        assert!(stats.errors.is_empty(), "{:?}", stats.errors);

        let (status, json) = post(&app, "/import", minimal_bundle().into()).await;
        assert_eq!(status, StatusCode::MULTI_STATUS, "{json}");
        assert_eq!(
            json["errors"],
            serde_json::json!([
                "CodeSystem 'http://example.org/handler-cs' import failed: Resource conflict: \
                 CodeSystem http://example.org/handler-cs|1.0 is owned by an authoritative \
                 source; an unattributed import cannot replace it"
            ])
        );
    }

    /// A failed closure rebuild is listed without the driver's text (#3646).
    #[tokio::test]
    async fn failed_closure_rebuild_is_listed_without_driver_text() {
        let (backend, app) = backend_and_app();
        backend
            .pool()
            .get()
            .unwrap()
            .execute_batch("DROP TABLE concept_closure_stale;")
            .unwrap();

        let (status, json) = post(&app, "/import?finalize=true", EMPTY_BUNDLE.into()).await;
        assert_eq!(status, StatusCode::MULTI_STATUS, "{json}");
        assert_eq!(
            json["errors"],
            serde_json::json!([format!("Closure rebuild failed: {SERVER_FAULT_MESSAGE}")])
        );
        let text = json.to_string();
        assert!(!text.contains("concept_closure_stale"), "{text}");
        assert!(!text.contains("no such table"), "{text}");
    }

    #[tokio::test]
    async fn import_invalid_json_returns_400() {
        let app = app();

        let req = Request::builder()
            .method("POST")
            .uri("/import")
            .header("content-type", "application/fhir+json")
            .body(Body::from("not json"))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 400);
    }
}

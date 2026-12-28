//! Import page HTTP tests (Slice F, design doc §7.7).
//!
//! Same two-fixture pattern as Slice C / D / E1 / E2:
//!
//! 1. **Closed loopback** (`127.0.0.1:1`) — the shell + degraded /
//!    OperationOutcome tests. `UpstreamClient::new_with_timeouts` at
//!    100 ms / 250 ms so `Connect` fires fast and the matrix stays
//!    under wallclock.
//! 2. **In-process axum mock** — spun up per test with a canned
//!    `POST /import` response so the ring asserts the 200 / 207 / 400
//!    / 413 wire contract without depending on a real HTS. Mock uses
//!    generous 2 s / 5 s timeouts because `tokio::spawn`ed
//!    `axum::serve` on a Windows current-thread `#[tokio::test]`
//!    runtime needs headroom to accept the first connection.
//!
//! Every mock-backed test polls `/__mock_ready` before firing the real
//! request — matches the pattern from `tests/value_sets.rs` and
//! `tests/concept_maps.rs`.

use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::IntoResponse,
    routing::{get, post},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::sync::Mutex;
use tower::ServiceExt;

// ── Shared fixtures ─────────────────────────────────────────────────────

fn app_with_timeouts(
    base_url: &str,
    request_timeout: Duration,
    connect_timeout: Duration,
) -> Router {
    let state = Arc::new(helios_hts_ui::HtsUiState {
        fhir_version: "R4",
        version: "9.9.9-test",
        upstream: helios_hts_ui::UpstreamClient::new_with_timeouts(
            base_url,
            request_timeout,
            connect_timeout,
        )
        .expect("test upstream base URL parses"),
        bundled_data_bytes: None,
        metrics_ring: Default::default(),
    });
    Router::new().nest("/ui", helios_hts_ui::router(state))
}

/// Router pointed at a real upstream (in-process mock). Generous
/// timeouts so a `tokio::spawn`ed `axum::serve` has time to accept
/// its first connection on Windows. Every Slice F test lives on the
/// mock leg (the pre-flight-gate test still needs the mock to
/// observe the "no `/import` request was recorded" assertion), so
/// the closed-loopback `app()` fixture from the sibling test files
/// is not needed here.
fn app_pointing_at(base_url: &str) -> Router {
    app_with_timeouts(base_url, Duration::from_secs(5), Duration::from_secs(2))
}

async fn body_text(response: axum::response::Response) -> String {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

// ── In-process mock upstream ─────────────────────────────────────────────

#[derive(Clone, Debug)]
#[allow(dead_code)] // `headers` inspected only when tests fail; kept for triage.
struct CapturedRequest {
    method: String,
    path: String,
    headers: HeaderMap,
    body: String,
}

#[derive(Clone)]
struct CannedResponse {
    status: StatusCode,
    /// Response body. `None` produces an empty body (used to model
    /// the 413 case where HTS often returns nothing).
    body: Option<Value>,
    /// Plain-text body, sent instead of `body` when set.
    text: Option<&'static str>,
}

impl CannedResponse {
    fn import_ok() -> Self {
        Self {
            status: StatusCode::OK,
            body: Some(json!({
                "code_systems": 2,
                "value_sets": 3,
                "concept_maps": 1,
                "concepts": 42,
            })),
            text: None,
        }
    }

    fn import_partial() -> Self {
        Self {
            status: StatusCode::MULTI_STATUS,
            body: Some(json!({
                "code_systems": 1,
                "value_sets": 0,
                "concept_maps": 0,
                "concepts": 5,
                "errors": [
                    "ValueSet.entry[3]: missing required field `url`",
                    "ConceptMap.entry[1]: reference to unknown CodeSystem",
                ],
            })),
            text: None,
        }
    }

    fn import_rejected() -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            body: Some(json!({
                "resourceType": "OperationOutcome",
                "issue": [{
                    "severity": "error",
                    "code": "invalid",
                    "diagnostics": "Body is not a FHIR Bundle: missing resourceType"
                }]
            })),
            text: None,
        }
    }

    fn import_too_large() -> Self {
        Self {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            body: None,
            text: None,
        }
    }
}

#[derive(Clone)]
struct MockState {
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    canned: Arc<Mutex<CannedResponse>>,
}

impl MockState {
    async fn snapshot(&self) -> Vec<CapturedRequest> {
        self.captured.lock().await.clone()
    }

    async fn set_canned(&self, response: CannedResponse) {
        *self.canned.lock().await = response;
    }
}

async fn mock_import_handler(
    State(state): State<MockState>,
    method: Method,
    req: Request<Body>,
) -> axum::response::Response {
    let (parts, body) = req.into_parts();
    let bytes = axum::body::to_bytes(body, 1024 * 1024)
        .await
        .unwrap_or_default();
    let body_str = String::from_utf8_lossy(&bytes).into_owned();
    state.captured.lock().await.push(CapturedRequest {
        method: method.to_string(),
        path: parts.uri.to_string(),
        headers: parts.headers.clone(),
        body: body_str,
    });
    let canned = state.canned.lock().await.clone();
    if let Some(text) = canned.text {
        return (canned.status, text).into_response();
    }
    match canned.body {
        Some(v) => (canned.status, axum::Json(v)).into_response(),
        None => (canned.status, "").into_response(),
    }
}

/// `GET /health` — mock's default answer so the Import page's
/// degraded probe returns a non-degraded shell. Tests that need a
/// specific import-response shape set the canned body via
/// `state.set_canned(...)`.
async fn mock_health_handler() -> axum::response::Response {
    (
        StatusCode::OK,
        axum::Json(json!({
            "status": "ok",
            "service": "hts",
            "version": "0.0.0-test",
            "backend": "sqlite",
            "uptime_seconds": 42,
        })),
    )
        .into_response()
}

async fn mock_fallback(
    State(state): State<MockState>,
    method: Method,
    req: Request<Body>,
) -> axum::response::Response {
    let (parts, body) = req.into_parts();
    let bytes = axum::body::to_bytes(body, 1024 * 1024)
        .await
        .unwrap_or_default();
    state.captured.lock().await.push(CapturedRequest {
        method: method.to_string(),
        path: format!("<fallback>{}", parts.uri),
        headers: parts.headers.clone(),
        body: String::from_utf8_lossy(&bytes).into_owned(),
    });
    (StatusCode::NOT_FOUND, "").into_response()
}

async fn start_mock() -> (String, MockState) {
    let state = MockState {
        captured: Arc::new(Mutex::new(Vec::new())),
        canned: Arc::new(Mutex::new(CannedResponse::import_ok())),
    };
    let router: Router = Router::new()
        .route("/__mock_ready", get(|| async { (StatusCode::OK, "ok") }))
        .route("/health", get(mock_health_handler))
        .route("/import", post(mock_import_handler))
        .fallback(mock_fallback)
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock upstream listener");
    let addr: SocketAddr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let base = format!("http://{addr}");
    let probe = reqwest::Client::builder()
        .timeout(Duration::from_millis(200))
        .build()
        .expect("build ready-probe client");
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let ready_url = format!("{base}/__mock_ready");
    loop {
        if std::time::Instant::now() >= deadline {
            break;
        }
        match probe.get(&ready_url).send().await {
            Ok(r) if r.status().is_success() => break,
            _ => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
    (base, state)
}

/// Minimal well-formed Bundle body used by every test that expects to
/// pass the pre-flight JSON gate. HTS only inspects it here through
/// the mock, so the shape is only "parseable JSON".
const VALID_BUNDLE: &str = r#"{"resourceType":"Bundle","type":"collection","entry":[]}"#;

fn encode_form(pairs: &[(&str, &str)]) -> String {
    let mut serializer = form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        serializer.append_pair(k, v);
    }
    serializer.finish()
}

// ── Tests ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn import_page_renders_full_shell_with_upload_form() {
    // Mock upstream so `/health` returns 200 and the degraded banner
    // stays off. Asserts the shell H1 + the paste-mode textarea id
    // (the only element other tests key off of) + that Fluent keys
    // don't leak raw.
    let (base, _state) = start_mock().await;
    let response = app_pointing_at(&base)
        .oneshot(
            axum::http::Request::get("/ui/hts/import")
                .header(header::ACCEPT_LANGUAGE, "en")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = body_text(response).await;

    assert!(
        html.contains("<!doctype html>"),
        "hard nav must render a full HTML page",
    );
    assert!(
        html.contains(">Import Terminology<"),
        "shell heading must be Fluent-resolved (en value: Import Terminology)",
    );
    assert!(
        html.contains(r#"id="hts-import-bundle""#),
        "paste-mode textarea must render on the shell",
    );
    assert!(
        html.contains(r#"id="hts-import-submit""#),
        "submit button must render",
    );
    assert!(
        !html.contains("Terminology backend not fully available"),
        "healthy upstream must NOT render the degraded banner",
    );

    // ── V3 stepped layout (#551) ────────────────────────────────────
    // Three numbered `.card` steps. The form IS step 1's card so all
    // three stay direct children of `<main class="content">`, which is
    // what `.content > .card ~ .card` in app.css needs to space them.
    for step in ["Choose source", "Review", "Result"] {
        assert!(
            html.contains(step),
            "the stepped layout must render the `{step}` step heading",
        );
    }
    assert!(
        html.contains(r#"<form class="card""#) && html.contains(r#"id="hts-import-form""#),
        "step 1 must be the form itself, carrying the shared .card class",
    );
    assert!(
        html.matches(r#"class="card-head""#).count() >= 3,
        "each of the three steps needs its own .card-head",
    );
    // Step 2's submit lives in a sibling card and is wired back to the
    // form with the HTML `form=` attribute — the nojs POST contract
    // depends on that association.
    assert!(
        html.contains(r#"form="hts-import-form""#),
        "the submit must be associated with the form it lives outside of",
    );
    // Step 3 is the htmx swap target and is itself a card.
    assert!(
        html.contains(r#"id="hts-import-status""#) && html.contains(r#"aria-live="polite""#),
        "the result step must be the polite live region htmx swaps into",
    );
    assert!(
        html.contains(r#"data-import-status="empty""#),
        "the untouched result step must announce the empty state",
    );
    // Step 2 must not fabricate a pre-flight entry count: HTS reports
    // counts only in the POST /import response. It shows the real
    // target URL instead.
    assert!(
        html.contains("/import<") || html.contains("/import</code>"),
        "the review step must name the real upstream target URL",
    );
    // Some keys collide with element ids by design (`hts-import-heading`
    // on the H1, `hts-import-submit` on the button, `hts-import-bundle`
    // on the textarea, `hts-import-status` on the status region) —
    // matches the naming used by the CS / VS / CM shells. The keys
    // below are safe to leak-check because none of them are used as
    // element ids or class names anywhere in the shell.
    for key in [
        "hts-import-title",
        "hts-import-source-paste",
        "hts-import-status-success",
        "hts-import-status-rejected",
        "hts-import-empty-bundle-error",
        "hts-import-invalid-json-error",
        "hts-import-step-source",
        "hts-import-step-review",
        "hts-import-step-result",
        "hts-import-file-hint",
        "hts-import-bundle-hint",
        "hts-import-review-target",
        "hts-import-review-request",
        "hts-import-review-accepted",
        "hts-import-review-existing",
        "hts-import-review-note",
    ] {
        assert!(
            !html.contains(key),
            "raw catalog key `{key}` leaked (missing Fluent value?)",
        );
    }
}

#[tokio::test]
async fn import_post_200_renders_success_summary() {
    let (base, state) = start_mock().await;
    state.set_canned(CannedResponse::import_ok()).await;

    let response = app_pointing_at(&base)
        .oneshot(
            axum::http::Request::builder()
                .method(Method::POST)
                .uri("/ui/hts/import")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header("HX-Request", "true")
                .header(header::AUTHORIZATION, "Bearer ui-import-token")
                .body(Body::from(encode_form(&[("bundle", VALID_BUNDLE)])))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = body_text(response).await;

    // V3 stepped layout (#551): the old `hts-import-status--ok` modifier
    // had no CSS rule, so the marker moved to a styling-free data
    // attribute and the *visual* distinction is carried by shared
    // primitives — `.notice` (no modifier) plus a green `.tag--matched`.
    assert!(
        html.contains(r#"data-import-status="success""#),
        "200 must render the success status marker; got: {}",
        &html[..html.len().min(400)],
    );
    assert!(
        html.contains(r#"<span class="tag tag--matched">"#),
        "success must be tagged with tag--matched",
    );
    assert!(
        !html.contains("notice notice--warn"),
        "success must NOT render the amber warn notice",
    );
    assert!(
        html.contains("Import complete"),
        "200 must render the success title (en value)",
    );
    // Counts table columns render numeric values, not "—".
    assert!(
        html.contains(">2<") && html.contains(">42<"),
        "counts table must render the values from the mock body",
    );

    // Verify the outgoing request headed to `/import` with the right
    // content-type.
    let captured = state.snapshot().await;
    let import = captured
        .iter()
        .find(|c| c.path == "/import")
        .expect("mock must have observed the /import POST");
    assert_eq!(import.method, "POST");
    let ct = import
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert!(
        ct.contains("application/fhir+json"),
        "outgoing Content-Type must be application/fhir+json; got: {ct}",
    );
    // The caller's bearer token goes on to HTS, so an `HTS_API_TOKEN`
    // server admits the import (#2878).
    assert_eq!(
        import
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
        Some("Bearer ui-import-token"),
    );
}

#[tokio::test]
async fn import_post_207_renders_partial_success_with_issue_list() {
    let (base, state) = start_mock().await;
    state.set_canned(CannedResponse::import_partial()).await;

    let response = app_pointing_at(&base)
        .oneshot(
            axum::http::Request::builder()
                .method(Method::POST)
                .uri("/ui/hts/import")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header("HX-Request", "true")
                .body(Body::from(encode_form(&[("bundle", VALID_BUNDLE)])))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = body_text(response).await;

    assert!(
        html.contains(r#"data-import-status="partial""#),
        "207 must render the partial status marker",
    );
    // The headline fix: partial-success must be visually distinct from
    // success — amber notice + a muted tag, not the plain notice + green
    // tag the 200 arm renders.
    assert!(
        html.contains(r#"class="notice notice--warn""#),
        "207 must render the amber warn notice",
    );
    assert!(
        html.contains(r#"<span class="tag tag--muted">"#),
        "207 must be tagged with tag--muted",
    );
    assert!(
        !html.contains("tag tag--matched"),
        "207 must NOT reuse the success (green) tag",
    );
    assert!(
        html.contains("Import partially succeeded"),
        "207 must render the partial-success title (en value)",
    );
    assert!(
        html.contains("<details"),
        "issue list must be inside a <details> expander",
    );
    assert!(
        !html.contains("class=\"addbox\""),
        "disclosures must be bare <details>, never the .addbox dropdown",
    );
    assert!(
        html.contains("2 issues"),
        "issues heading must be plural-selected (en 'other' arm)",
    );
    assert!(
        html.contains("missing required field"),
        "individual issue strings must be rendered inside the list",
    );
    let captured = state.snapshot().await;
    let import = captured
        .iter()
        .find(|c| c.path == "/import")
        .expect("mock must have observed the /import POST");
    assert!(
        import.headers.get(header::AUTHORIZATION).is_none(),
        "no Authorization header is invented when the caller sent none",
    );
}

#[tokio::test]
async fn import_post_400_renders_outcome_partial() {
    assert_renders_rejection(CannedResponse::import_rejected()).await;
}

/// HTS refuses a bundle whose code system hierarchy is too large to index with
/// a 422, which must not be read as an import summary.
#[tokio::test]
async fn import_post_422_renders_outcome_partial() {
    assert_renders_rejection(CannedResponse {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        ..CannedResponse::import_rejected()
    })
    .await;
}

/// Submits `VALID_BUNDLE` over htmx against a mock that answers `canned`.
async fn submit_and_render(canned: CannedResponse) -> String {
    let (base, state) = start_mock().await;
    state.set_canned(canned).await;

    let response = app_pointing_at(&base)
        .oneshot(
            axum::http::Request::builder()
                .method(Method::POST)
                .uri("/ui/hts/import")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header("HX-Request", "true")
                .body(Body::from(encode_form(&[("bundle", VALID_BUNDLE)])))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    body_text(response).await
}

/// The empty 408 of the HTS timeout layer: name the timeout, show no raw
/// panel, and do not claim that nothing was written.
#[tokio::test]
async fn import_post_empty_408_says_the_server_timed_out() {
    let html = submit_and_render(CannedResponse {
        status: StatusCode::REQUEST_TIMEOUT,
        body: None,
        text: None,
    })
    .await;

    assert!(html.contains(r#"data-import-status="rejected""#), "{html}");
    assert!(html.contains("Import timed out"), "{html}");
    assert!(
        html.contains("The server timed out before the import finished (HTTP 408)."),
        "{html}",
    );
    assert!(!html.contains("Import rejected"), "{html}");
    assert!(!html.contains("Nothing was written"), "{html}");
    assert!(
        !html.contains("Raw response") && !html.contains("null"),
        "an empty body must not open a raw panel: {html}",
    );
}

#[tokio::test]
async fn import_post_plain_text_400_keeps_the_body_and_names_the_status() {
    let html = submit_and_render(CannedResponse {
        status: StatusCode::BAD_REQUEST,
        body: None,
        text: Some("bad <b>gateway</b> request"),
    })
    .await;
    // Fluent wraps placeables in bidi isolation marks.
    let html = html.replace(['\u{2068}', '\u{2069}'], "");

    assert!(html.contains("Import rejected"), "{html}");
    assert!(
        html.contains("The server answered HTTP 400 without an OperationOutcome."),
        "{html}",
    );
    assert!(html.contains("Nothing was written"), "{html}");
    assert!(html.contains("Raw response"), "{html}");
    assert!(
        html.contains("gateway") && !html.contains("<b>gateway</b>"),
        "the raw body must be shown, escaped: {html}",
    );
    assert!(!html.contains("null"), "{html}");
}

async fn assert_renders_rejection(canned: CannedResponse) {
    let html = submit_and_render(canned).await;

    assert!(
        html.contains(r#"data-import-status="rejected""#),
        "a rejection must render the rejected status marker",
    );
    assert!(
        html.contains(r#"<span class="tag tag--excluded">"#),
        "a rejection must be tagged with tag--excluded",
    );
    assert!(
        html.contains(r#"class="notice notice--warn""#),
        "a rejection must render the amber warn notice",
    );
    assert!(
        html.contains("Import rejected"),
        "a rejection must render the rejected title (en value)",
    );
    assert!(
        html.contains(r#"data-severity="error""#),
        "a rejection must render the shared OperationOutcome partial in error severity",
    );
    assert!(
        html.contains("Body is not a FHIR Bundle"),
        "the outcome diagnostics must reach the rendered body",
    );
    assert!(
        html.contains("Nothing was written") && html.contains("Raw response"),
        "a rejection must keep its note and the raw panel",
    );
    assert!(
        !html.contains("The server answered HTTP") && !html.contains("timed out"),
        "an OperationOutcome explains itself; no bare status message",
    );
}

#[tokio::test]
async fn import_post_413_renders_too_large_guidance() {
    let (base, state) = start_mock().await;
    state.set_canned(CannedResponse::import_too_large()).await;

    let response = app_pointing_at(&base)
        .oneshot(
            axum::http::Request::builder()
                .method(Method::POST)
                .uri("/ui/hts/import")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header("HX-Request", "true")
                .body(Body::from(encode_form(&[("bundle", VALID_BUNDLE)])))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = body_text(response).await;

    assert!(
        html.contains(r#"data-import-status="too-large""#),
        "413 must render the too-large status marker",
    );
    assert!(
        html.contains(r#"class="notice notice--warn""#),
        "413 must render the amber warn notice",
    );
    assert!(
        html.contains("Bundle too large"),
        "413 must render the too-large title (en value)",
    );
    assert!(
        html.contains("Split the Bundle"),
        "413 must render the split-the-Bundle hint from `hts-import-too-large-hint`",
    );
}

#[tokio::test]
async fn import_pre_flight_empty_bundle_returns_outcome_without_calling_hts() {
    // The pre-flight gate must catch an empty paste and render an
    // OperationOutcome without round-tripping to HTS. Mock captures
    // every incoming request, so the assertion is "no `/import`
    // request was recorded".
    let (base, state) = start_mock().await;
    state.set_canned(CannedResponse::import_ok()).await;

    let response = app_pointing_at(&base)
        .oneshot(
            axum::http::Request::builder()
                .method(Method::POST)
                .uri("/ui/hts/import")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header("HX-Request", "true")
                .body(Body::from(encode_form(&[("bundle", "")])))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = body_text(response).await;

    assert!(
        html.contains(r#"data-severity="error""#),
        "empty bundle must render the invalid-input outcome",
    );

    let captured = state.snapshot().await;
    assert!(
        !captured.iter().any(|c| c.path == "/import"),
        "empty-bundle gate MUST NOT round-trip to HTS; captured: {:?}",
        captured.iter().map(|c| &c.path).collect::<Vec<_>>(),
    );
}

// Note: dual-mode (htmx GET returns just the upload-form partial)
// is covered by `route_enum.rs::ROUTES` — the matrix walks
// `/ui/hts/import` with `HX-Request: true` and asserts the response
// is 200 + `Vary: HX-Request`, and the shell-marker walk asserts the
// paste-mode textarea id is present on the full-page cell. That
// keeps the `import.rs` ring at the ≤ 6 `#[tokio::test]` budget
// (matches the constraint from the Slice F task brief).

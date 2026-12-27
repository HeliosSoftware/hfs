//! Behaviour the tx-ecosystem IG asks for in its smaller groups (#4132),
//! through the same HTTP contract on both stores.

mod common;

use axum::http::StatusCode;
use serde_json::{Value, json};

enum App {
    #[cfg(feature = "sqlite")]
    Sqlite(common::TestApp),
    #[cfg(feature = "postgres")]
    Postgres(common::TestAppPg),
}

impl App {
    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let body = body.to_string();
        match self {
            #[cfg(feature = "sqlite")]
            Self::Sqlite(app) => app.post_fhir(path, body).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(app) => app.post_fhir(path, body).await,
        }
    }

    async fn post_ok(&self, path: &str, body: Value) -> Value {
        let (status, response) = self.post(path, body).await;
        assert_eq!(status, StatusCode::OK, "{path}: {response}");
        response
    }

    async fn import(&self, bundle: Value) {
        let bundle = bundle.to_string();
        match self {
            #[cfg(feature = "sqlite")]
            Self::Sqlite(app) => app.import_bundle_ok(&bundle).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(app) => app.import_bundle_ok(&bundle).await,
        };
    }
}

fn parameters(entries: Value) -> Value {
    json!({"resourceType": "Parameters", "parameter": entries})
}

fn bundle(resources: &[Value]) -> Value {
    json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": resources.iter().map(|r| json!({"resource": r})).collect::<Vec<_>>(),
    })
}

/// The value of the one top-level parameter called `name`, if any.
fn value<'a>(response: &'a Value, name: &str) -> Option<&'a Value> {
    response["parameter"]
        .as_array()
        .unwrap_or_else(|| panic!("not a Parameters resource: {response}"))
        .iter()
        .find(|p| p["name"] == name)
        .and_then(|p| {
            p.as_object()?
                .iter()
                .find(|(key, _)| key.starts_with("value") || *key == "resource")
                .map(|(_, value)| value)
        })
}

/// `(message id, severity, issue code, tx-issue-type, text)` of each issue.
fn issues(outcome: &Value) -> Vec<(String, String, String, String, String)> {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    outcome["issue"]
        .as_array()
        .unwrap_or_else(|| panic!("not an OperationOutcome: {outcome}"))
        .iter()
        .map(|issue| {
            (
                text(&issue["extension"][0]["valueString"]),
                text(&issue["severity"]),
                text(&issue["code"]),
                text(&issue["details"]["coding"][0]["code"]),
                text(&issue["details"]["text"]),
            )
        })
        .collect()
}

fn validation_issues(response: &Value) -> Vec<(String, String, String, String, String)> {
    value(response, "issues").map(issues).unwrap_or_default()
}

fn code_system(url: &str, version: &str, concepts: Value) -> Value {
    json!({
        "resourceType": "CodeSystem",
        "url": url,
        "version": version,
        "status": "active",
        "caseSensitive": true,
        "content": "complete",
        "concept": concepts,
    })
}

fn enumerating(url: &str, system: &str, codes: &[&str]) -> Value {
    json!({
        "resourceType": "ValueSet",
        "url": url,
        "version": "1.0.0",
        "status": "active",
        "compose": {"include": [{
            "system": system,
            "concept": codes.iter().map(|c| json!({"code": c})).collect::<Vec<_>>(),
        }]},
    })
}

// ── regex filters ────────────────────────────────────────────────────────────

/// A regex filter that does not compile is refused, on `$expand` and on
/// `$validate-code`, with a text that names the pattern.
async fn assert_invalid_regex_is_named(app: App) {
    let system = "http://example.org/4132/regex/cs";
    app.import(bundle(&[code_system(
        system,
        "1",
        json!([{"code": "a", "display": "A"}]),
    )]))
    .await;
    let value_set = json!({
        "resourceType": "ValueSet",
        "url": "http://example.org/4132/regex/vs",
        "status": "active",
        "compose": {"include": [{
            "system": system,
            "filter": [{"property": "code", "op": "regex", "value": "[unclosed(regex"}],
        }]},
    });
    for (path, extra) in [
        ("/ValueSet/$expand", json!([])),
        (
            "/ValueSet/$validate-code",
            json!([{"name": "system", "valueUri": system}, {"name": "code", "valueCode": "a"}]),
        ),
    ] {
        let mut entries = vec![json!({"name": "valueSet", "resource": value_set})];
        entries.extend(extra.as_array().expect("array").iter().cloned());
        let (status, outcome) = app.post(path, parameters(Value::Array(entries))).await;
        assert!(status.is_client_error(), "{path}: {status} {outcome}");
        let found = issues(&outcome);
        assert_eq!(found[0].3, "vs-invalid", "{path}: {outcome}");
        assert!(
            found[0]
                .4
                .contains("The regex '[unclosed(regex' is not valid"),
            "{path}: {outcome}"
        );
    }
}

macro_rules! on_both_stores {
    ($($contract:ident => $sqlite:ident, $postgres:ident;)*) => {$(
        #[cfg(feature = "sqlite")]
        #[tokio::test]
        async fn $sqlite() {
            $contract(App::Sqlite(common::TestApp::with_resource_store())).await;
        }

        #[cfg(feature = "postgres")]
        #[tokio::test(flavor = "multi_thread")]
        async fn $postgres() {
            // A database of its own: what is refused is known store-wide.
            $contract(App::Postgres(common::TestAppPg::new_isolated().await)).await;
        }
    )*};
}

on_both_stores! {
    assert_invalid_regex_is_named => invalid_regex_is_named_sqlite, invalid_regex_is_named_postgres;
}

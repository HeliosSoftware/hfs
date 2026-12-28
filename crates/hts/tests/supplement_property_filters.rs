//! Compose filters on properties that only a CodeSystem supplement defines,
//! through the same HTTP contract on both stores (#4139).
//!
//! * A filter reads the property values of the code system and of the
//!   supplements in use where the compose is evaluated: the request's
//!   (`useSupplement`), those the value set asks for (`valueset-supplement`),
//!   those a value set that imports it asks for, and global ones.
//! * A supplement that is not in use, or that is for another version of the
//!   code system, changes nothing.
//! * `$expand` and `$validate-code` agree.
//! * An expansion computed before a supplement was written, changed or
//!   deleted is not served afterwards.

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

    async fn delete(&self, path: &str) -> StatusCode {
        match self {
            #[cfg(feature = "sqlite")]
            Self::Sqlite(app) => app.delete_fhir(path).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(app) => app.delete_fhir(path).await,
        }
    }

    async fn import(&self, entries: Value) {
        let bundle =
            json!({"resourceType": "Bundle", "type": "collection", "entry": entries}).to_string();
        match self {
            #[cfg(feature = "sqlite")]
            Self::Sqlite(app) => app.import_bundle_ok(&bundle).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(app) => app.import_bundle_ok(&bundle).await,
        };
    }

    /// The codes of `$expand` with these parameters, sorted.
    async fn expand(&self, parameter: Value) -> Vec<String> {
        let (status, response) = self
            .post(
                "/ValueSet/$expand",
                json!({"resourceType": "Parameters", "parameter": parameter}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{parameter}: {response}");
        let mut codes: Vec<String> = response["expansion"]["contains"]
            .as_array()
            .map(|contains| {
                contains
                    .iter()
                    .filter_map(|c| c["code"].as_str())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        codes.sort();
        codes
    }

    /// The codes of the stored value set `url`.
    async fn expand_url(&self, url: &str) -> Vec<String> {
        self.expand(json!([{"name": "url", "valueUri": url}])).await
    }

    /// The codes among `candidates` that `$validate-code` finds in the value
    /// set, with `extra` request parameters.
    async fn members(
        &self,
        url: &str,
        system: &str,
        candidates: &[&str],
        extra: &[Value],
    ) -> Vec<String> {
        let mut found = Vec::new();
        for code in candidates {
            let mut parameter = vec![
                json!({"name": "url", "valueUri": url}),
                json!({"name": "system", "valueUri": system}),
                json!({"name": "code", "valueCode": code}),
            ];
            parameter.extend(extra.iter().cloned());
            let (status, response) = self
                .post(
                    "/ValueSet/$validate-code",
                    json!({"resourceType": "Parameters", "parameter": parameter}),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{url} {code}: {response}");
            let result = response["parameter"]
                .as_array()
                .and_then(|list| list.iter().find(|p| p["name"] == "result"))
                .and_then(|p| p["valueBoolean"].as_bool())
                .unwrap_or_else(|| panic!("no result for {url} {code}: {response}"));
            if result {
                found.push((*code).to_string());
            }
        }
        found
    }
}

const VALUESET_SUPPLEMENT: &str = "http://hl7.org/fhir/StructureDefinition/valueset-supplement";
const GLOBAL: &str = "http://hl7.org/fhir/StructureDefinition/codesystem-supplement-global";
const ALL: [&str; 5] = ["c1", "c2", "c3", "c4", "c5"];

fn codes(expected: &[&str]) -> Vec<String> {
    expected.iter().map(|c| (*c).to_string()).collect()
}

/// A supplement of `target` that declares `property` and gives `values` as
/// `(code, value)`.
fn supplement(url: &str, target: &str, property: &str, values: &[(&str, &str)]) -> Value {
    json!({
        "resourceType": "CodeSystem", "url": url, "version": "0.1.0",
        "status": "active", "content": "supplement", "supplements": target,
        "property": [{"code": property, "type": "code"}],
        "concept": values.iter().map(|(code, value)| json!({
            "code": code,
            "property": [{"code": property, "valueCode": value}]
        })).collect::<Vec<_>>()
    })
}

/// A value set over `system` with one filter, asking for `asks`.
fn filtered(url: &str, system: &str, filter: Value, asks: &[&str]) -> Value {
    let mut value_set = json!({
        "resourceType": "ValueSet", "url": url, "version": "1.0.0", "status": "active",
        "compose": {"include": [{"system": system, "filter": [filter]}]}
    });
    if !asks.is_empty() {
        value_set["extension"] = asks
            .iter()
            .map(|asked| json!({"url": VALUESET_SUPPLEMENT, "valueCanonical": asked}))
            .collect();
    }
    value_set
}

fn filter(property: &str, op: &str, value: &str) -> Value {
    json!({"property": property, "op": op, "value": value})
}

async fn assert_filter_contract(app: App) {
    let root = format!(
        "http://example.org/supplement-props/{}",
        uuid::Uuid::new_v4()
    );
    let base = format!("{root}/base");
    let supp = format!("{root}/supp");
    let supp_kind = format!("{root}/supp-kind");
    let supp_old = format!("{root}/supp-old");
    let supp_tier = format!("{root}/supp-tier");
    let vs = |name: &str| format!("{root}/vs-{name}");
    let entry = |resource: Value| json!({"resource": resource});

    let mut global_tier = supplement(&supp_tier, &base, "tier", &[("c4", "gold")]);
    global_tier["extension"] = json!([{"url": GLOBAL, "valueBoolean": true}]);
    // Global, but for a version of the code system that is not the stored
    // one: its values are never read.
    let mut global_old = supplement(
        &supp_old,
        &format!("{base}|0.9.0"),
        "band",
        &[("c3", "urgent")],
    );
    global_old["extension"] = json!([{"url": GLOBAL, "valueBoolean": true}]);

    let urgent = || filter("band", "=", "urgent");
    app.import(json!([
        entry(json!({
            "resourceType": "CodeSystem", "url": base, "version": "1.0.0",
            "status": "active", "content": "complete", "caseSensitive": true,
            "property": [{"code": "kind", "type": "code"}],
            "concept": [
                {"code": "c1", "display": "One",
                 "property": [{"code": "kind", "valueCode": "a"}]},
                {"code": "c2", "display": "Two",
                 "property": [{"code": "kind", "valueCode": "b"}]},
                {"code": "c3", "display": "Three"},
                {"code": "c4", "display": "Four"},
                {"code": "c5", "display": "Five", "extension": [{
                    "url": "http://hl7.org/fhir/StructureDefinition/structuredefinition-standards-status",
                    "valueCode": "deprecated"
                }]}
            ]
        })),
        // `band` is a property of the supplement alone.
        entry(supplement(
            &supp,
            &base,
            "band",
            &[("c1", "urgent"), ("c2", "routine"), ("c5", "urgent")]
        )),
        // `kind` is a property of the code system that this supplement
        // declares too, with a value for one more code.
        entry(supplement(&supp_kind, &base, "kind", &[("c4", "a")])),
        entry(global_tier),
        entry(global_old),
        entry(filtered(&vs("asks"), &base, urgent(), &[&supp])),
        entry(filtered(&vs("plain"), &base, urgent(), &[])),
        entry(filtered(
            &vs("in"),
            &base,
            filter("band", "in", "urgent,routine"),
            &[&supp]
        )),
        entry(filtered(
            &vs("not-in"),
            &base,
            filter("band", "not-in", "urgent"),
            &[&supp]
        )),
        entry(filtered(
            &vs("exists"),
            &base,
            filter("band", "exists", "true"),
            &[&supp]
        )),
        entry(filtered(
            &vs("not-exists"),
            &base,
            filter("band", "exists", "false"),
            &[&supp]
        )),
        entry(filtered(
            &vs("regex"),
            &base,
            filter("band", "regex", "ur.*"),
            &[&supp]
        )),
        entry(filtered(&vs("kind"), &base, filter("kind", "=", "a"), &[])),
        entry(filtered(
            &vs("kind-asks"),
            &base,
            filter("kind", "=", "a"),
            &[&supp_kind]
        )),
        entry(filtered(
            &vs("tier"),
            &base,
            filter("tier", "=", "gold"),
            &[]
        )),
        // The filter beside a list of codes, as in the IG's `-prop-base`. The
        // list holds every code the filter selects: an include with both is
        // not valid FHIR (vsd-3), and the two stores differ on a list that
        // would leave some of them out.
        entry(json!({
            "resourceType": "ValueSet", "url": vs("both"), "version": "1.0.0",
            "status": "active",
            "extension": [{"url": VALUESET_SUPPLEMENT, "valueCanonical": supp}],
            "compose": {"include": [{
                "system": base,
                "concept": [{"code": "c1"}, {"code": "c4"}, {"code": "c5"}],
                "filter": [urgent()]
            }]}
        })),
        // Asked for with a `useSupplement` expansion parameter on the compose.
        entry(json!({
            "resourceType": "ValueSet", "url": vs("parameter"), "version": "1.0.0",
            "status": "active",
            "compose": {
                "extension": [{
                    "url": "http://hl7.org/fhir/StructureDefinition/valueset-expansion-parameter",
                    "extension": [
                        {"url": "name", "valueCode": "useSupplement"},
                        {"url": "value", "valueCanonical": supp}
                    ]
                }],
                "include": [{"system": base, "filter": [urgent()]}]
            }
        })),
        // A value set that asks for nothing imports one that asks.
        entry(json!({
            "resourceType": "ValueSet", "url": vs("imports-asking"), "version": "1.0.0",
            "status": "active",
            "compose": {"include": [
                {"valueSet": [vs("asks")]},
                // Its own filter is outside what the import asks for.
                {"system": base, "filter": [filter("band", "=", "routine")]}
            ]}
        })),
        // A value set that asks imports one that does not.
        entry(json!({
            "resourceType": "ValueSet", "url": vs("asking-imports"), "version": "1.0.0",
            "status": "active",
            "extension": [{"url": VALUESET_SUPPLEMENT, "valueCanonical": supp}],
            "compose": {"include": [{"valueSet": [vs("plain")]}]}
        })),
        // Nobody asks.
        entry(json!({
            "resourceType": "ValueSet", "url": vs("plain-imports"), "version": "1.0.0",
            "status": "active",
            "compose": {"include": [{"valueSet": [vs("plain")]}]}
        })),
        // The supplement's values take codes out as well.
        entry(json!({
            "resourceType": "ValueSet", "url": vs("excludes"), "version": "1.0.0",
            "status": "active",
            "extension": [{"url": VALUESET_SUPPLEMENT, "valueCanonical": supp}],
            "compose": {
                "include": [{"system": base}],
                "exclude": [{"system": base, "filter": [urgent()]}]
            }
        }))
    ]))
    .await;

    // What each stored value set holds, by `$expand` and by `$validate-code`.
    let expected: [(&str, &[&str]); 17] = [
        ("asks", &["c1", "c5"]),
        ("parameter", &["c1", "c5"]),
        ("plain", &[]),
        ("in", &["c1", "c2", "c5"]),
        ("not-in", &["c2", "c3", "c4"]),
        ("exists", &["c1", "c2", "c5"]),
        ("not-exists", &["c3", "c4"]),
        ("regex", &["c1", "c5"]),
        // A supplement not in use adds nothing to the code system's own
        // property; in use, its values count beside the code system's.
        ("kind", &["c1"]),
        ("kind-asks", &["c1", "c4"]),
        // A global supplement is in use without being asked for.
        ("tier", &["c4"]),
        ("both", &["c1", "c5"]),
        ("imports-asking", &["c1", "c5"]),
        ("asking-imports", &["c1", "c5"]),
        ("plain-imports", &[]),
        ("excludes", &["c2", "c3", "c4"]),
        // Asked a second time: the answer does not depend on what was
        // computed for another value set in between.
        ("plain", &[]),
    ];
    for (name, holds) in expected {
        assert_eq!(
            app.expand_url(&vs(name)).await,
            codes(holds),
            "$expand {name}"
        );
        assert_eq!(
            app.members(&vs(name), &base, &ALL, &[]).await,
            codes(holds),
            "$validate-code {name}"
        );
    }
    // And once more, now that each has been computed (and kept, where the
    // server keeps expansions).
    for (name, holds) in expected {
        assert_eq!(
            app.expand_url(&vs(name)).await,
            codes(holds),
            "$expand {name} again"
        );
    }

    // A deprecated code that the filter selects is valid, and the warning
    // about it is about the coding, like the one for an inactive code.
    let (status, response) = app
        .post(
            "/ValueSet/$validate-code",
            json!({"resourceType": "Parameters", "parameter": [
                {"name": "url", "valueUri": vs("asks")},
                {"name": "coding", "valueCoding": {"system": base, "code": "c5"}}
            ]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let parameter = |name: &str| {
        response["parameter"]
            .as_array()
            .and_then(|list| list.iter().find(|p| p["name"] == name))
            .cloned()
            .unwrap_or_default()
    };
    assert_eq!(parameter("result")["valueBoolean"], true, "{response}");
    assert_eq!(parameter("status")["valueCode"], "deprecated", "{response}");
    let issues = &parameter("issues")["resource"]["issue"];
    assert_eq!(issues.as_array().map(Vec::len), Some(1), "{response}");
    assert_eq!(issues[0]["severity"], "warning", "{response}");
    assert_eq!(issues[0]["expression"], json!(["Coding"]), "{response}");

    // The request asks: `useSupplement` applies to the value set named and
    // to those it imports.
    let asking = json!({"name": "useSupplement", "valueCanonical": supp});
    for name in ["plain", "plain-imports"] {
        assert_eq!(
            app.expand(json!([{"name": "url", "valueUri": vs(name)}, asking]))
                .await,
            codes(&["c1", "c5"]),
            "$expand {name} with useSupplement"
        );
        assert_eq!(
            app.members(&vs(name), &base, &ALL, std::slice::from_ref(&asking))
                .await,
            codes(&["c1", "c5"]),
            "$validate-code {name} with useSupplement"
        );
        // The request that does not ask is answered as before.
        assert_eq!(app.expand_url(&vs(name)).await, codes(&[]), "{name} after");
        assert_eq!(
            app.members(&vs(name), &base, &ALL, &[]).await,
            codes(&[]),
            "$validate-code {name} after"
        );
    }

    // A value set in the request.
    let inline = |asks: &[&str]| filtered(&vs("inline"), &base, urgent(), asks);
    assert_eq!(
        app.expand(json!([{"name": "valueSet", "resource": inline(&[&supp])}]))
            .await,
        codes(&["c1", "c5"]),
        "inline value set that asks"
    );
    assert_eq!(
        app.expand(json!([{"name": "valueSet", "resource": inline(&[])}]))
            .await,
        codes(&[]),
        "inline value set that does not ask"
    );
    assert_eq!(
        app.expand(json!([{"name": "valueSet", "resource": inline(&[])}, asking]))
            .await,
        codes(&["c1", "c5"]),
        "inline value set, the request asks"
    );
    assert_eq!(
        app.expand(json!([{"name": "valueSet", "resource": inline(&[])}]))
            .await,
        codes(&[]),
        "inline value set that does not ask, again"
    );

    // ── Supplements written, changed and deleted after an expansion ─────────
    let supp_late = format!("{root}/supp-late");
    app.import(json!([
        entry(filtered(&vs("late"), &base, filter("grade", "=", "x"), &[])),
        entry(json!({
            "resourceType": "ValueSet", "url": vs("late-imports"), "version": "1.0.0",
            "status": "active",
            "compose": {"include": [{"valueSet": [vs("late")]}]}
        }))
    ]))
    .await;
    for name in ["late", "late-imports"] {
        assert_eq!(app.expand_url(&vs(name)).await, codes(&[]), "{name} before");
        assert_eq!(app.members(&vs(name), &base, &ALL, &[]).await, codes(&[]));
    }

    let late = |values: &[(&str, &str)]| {
        let mut late = supplement(&supp_late, &base, "grade", values);
        late["id"] = json!(format!("late-{}", uuid::Uuid::new_v4().simple()));
        late["extension"] = json!([{"url": GLOBAL, "valueBoolean": true}]);
        late
    };
    let written = late(&[("c2", "x")]);
    let late_id = written["id"].as_str().expect("id").to_string();
    app.import(json!([entry(written)])).await;
    for name in ["late", "late-imports"] {
        assert_eq!(
            app.expand_url(&vs(name)).await,
            codes(&["c2"]),
            "{name} written"
        );
        assert_eq!(
            app.members(&vs(name), &base, &ALL, &[]).await,
            codes(&["c2"]),
            "{name} written"
        );
    }

    // The value of `c2` is replaced: an import adds to what is stored, so a
    // concept the new content left out would keep its value on PostgreSQL.
    let mut changed = late(&[("c2", "y"), ("c3", "x")]);
    changed["id"] = json!(late_id);
    app.import(json!([entry(changed)])).await;
    for name in ["late", "late-imports"] {
        assert_eq!(
            app.expand_url(&vs(name)).await,
            codes(&["c3"]),
            "{name} changed"
        );
        assert_eq!(
            app.members(&vs(name), &base, &ALL, &[]).await,
            codes(&["c3"]),
            "{name} changed"
        );
    }

    let status = app.delete(&format!("/CodeSystem/{late_id}")).await;
    assert!(status.is_success(), "delete supplement: {status}");
    for name in ["late", "late-imports"] {
        assert_eq!(
            app.expand_url(&vs(name)).await,
            codes(&[]),
            "{name} deleted"
        );
        assert_eq!(
            app.members(&vs(name), &base, &ALL, &[]).await,
            codes(&[]),
            "{name} deleted"
        );
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn supplement_property_filters_sqlite() {
    assert_filter_contract(App::Sqlite(common::TestApp::with_resource_store())).await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn supplement_property_filters_postgres() {
    // A database of its own: writing a supplement that declares properties
    // drops every stored expansion of the database.
    assert_filter_contract(App::Postgres(common::TestAppPg::new_isolated().await)).await;
}

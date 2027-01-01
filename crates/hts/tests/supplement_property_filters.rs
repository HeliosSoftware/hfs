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
//! * A value set reached along several paths is evaluated again only where
//!   other supplements that it could read are asked for.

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

    async fn put(&self, path: &str, body: &Value) -> StatusCode {
        let body = body.to_string();
        match self {
            #[cfg(feature = "sqlite")]
            Self::Sqlite(app) => app.put_fhir(path, body).await.0,
            #[cfg(feature = "postgres")]
            Self::Postgres(app) => app.put_fhir(path, &body, None).await.0,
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

    // A value set written in VCL is a compose like any other: its filters
    // read the supplements the request asks for, and the global ones.
    let vcl = |expression: String| format!("http://fhir.org/VCL?v1={expression}");
    assert_eq!(
        app.expand(json!([
            {"name": "url", "valueUri": vcl(format!("({base})band=urgent"))},
            asking
        ]))
        .await,
        codes(&["c1", "c5"]),
        "VCL, the request asks"
    );
    assert_eq!(
        app.expand_url(&vcl(format!("({base})band=urgent"))).await,
        codes(&[]),
        "VCL, nobody asks"
    );
    assert_eq!(
        app.expand_url(&vcl(format!("({base})tier=gold"))).await,
        codes(&["c4"]),
        "VCL, a global supplement"
    );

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

/// A value set cannot put a supplement in use by writing, on a filter, the
/// note the server keeps there for itself: such a key is an unknown element.
/// Every shape a compose arrives in, with and without a text `filter`, paged
/// and not, on the first request and on the next.
async fn assert_forged_marks_are_ignored(app: App) {
    let root = format!("http://example.org/forged-marks/{}", uuid::Uuid::new_v4());
    let tag = uuid::Uuid::new_v4().simple().to_string();
    let base = format!("{root}/base");
    let display = [
        ("c1", "Alpha one"),
        ("c2", "Alpha two"),
        ("c3", "Alpha three"),
        ("c4", "Beta four"),
        ("c5", "Beta five"),
        ("c6", "Alpha six"),
    ];
    let kind_a = ["c1", "c5"];
    let concept = |code: &str, text: &str, urgent: bool| {
        let mut property = Vec::new();
        if kind_a.contains(&code) || urgent {
            property.push(json!({"code": "kind", "valueCode": "a"}));
        }
        if urgent {
            property.push(json!({"code": "band", "valueCode": "urgent"}));
        }
        json!({"code": code, "display": text, "property": property})
    };
    // Stored, declares `band` and `kind`, and nobody asks for it.
    let mut unasked = supplement(
        &format!("{root}/supp"),
        &base,
        "band",
        &[("c1", "urgent"), ("c3", "urgent")],
    );
    unasked["id"] = json!(format!("supp-{tag}"));
    unasked["property"] =
        json!([{"code": "band", "type": "code"}, {"code": "kind", "type": "code"}]);
    unasked["concept"][1]["property"] = json!([
        {"code": "band", "valueCode": "urgent"},
        {"code": "kind", "valueCode": "a"}
    ]);
    app.import(json!([
        {"resource": {
            "resourceType": "CodeSystem", "id": format!("base-{tag}"), "url": base,
            "version": "1.0.0", "status": "active", "content": "complete",
            "caseSensitive": true,
            "property": [{"code": "kind", "type": "code"}],
            "concept": display.iter().map(|(code, text)| concept(code, text, false)).collect::<Vec<_>>()
        }},
        {"resource": unasked},
        // Not a supplement at all: another code system with the same codes.
        {"resource": {
            "resourceType": "CodeSystem", "id": format!("other-{tag}"),
            "url": format!("{root}/other"), "version": "0.1.0", "status": "active",
            "content": "complete", "caseSensitive": true,
            "property": [{"code": "kind", "type": "code"}, {"code": "band", "type": "code"}],
            "concept": [concept("c2", "Two", true), concept("c6", "Six", true)]
        }}
    ]))
    .await;

    let filters: [(Value, &[&str]); 4] = [
        (filter("band", "=", "urgent"), &[]),
        (filter("kind", "=", "a"), &["c1", "c5"]),
        (filter("kind", "!=", "a"), &["c2", "c3", "c4", "c6"]),
        (filter("band", "exists", "true"), &[]),
    ];
    let extras: [(&str, Vec<Value>, Option<&str>); 5] = [
        ("", vec![], None),
        (
            "filter",
            vec![json!({"name": "filter", "valueString": "alpha"})],
            Some("alpha"),
        ),
        (
            "short filter",
            vec![json!({"name": "filter", "valueString": "alp"})],
            Some("alp"),
        ),
        (
            "count",
            vec![json!({"name": "count", "valueInteger": 5})],
            None,
        ),
        (
            "filter and count",
            vec![
                json!({"name": "filter", "valueString": "alpha"}),
                json!({"name": "count", "valueInteger": 5}),
            ],
            Some("alpha"),
        ),
    ];
    let mut number = 0;
    for target in ["supp", "other"] {
        // The row ids a client could guess, under the key names it could.
        let ids = [format!("{target}-{tag}|0.1.0"), format!("{target}-{tag}")];
        for key in ["hts-supplements", "hts-supplements-"] {
            for (plain, selects) in &filters {
                let mut forged = plain.clone();
                forged[key] = ids.iter().map(|id| json!({"id": id})).collect();
                for (what, extra, text) in &extras {
                    let expected: Vec<String> = selects
                        .iter()
                        .filter(|code| {
                            text.is_none_or(|text| {
                                display
                                    .iter()
                                    .any(|(c, d)| c == *code && d.to_lowercase().contains(text))
                            })
                        })
                        .map(|code| (*code).to_string())
                        .collect();
                    number += 1;
                    let url = format!("{root}/vs-{number}");
                    let value_set = filtered(&url, &base, forged.clone(), &[]);
                    let with = |first: Value| {
                        let mut parameter = vec![first];
                        parameter.extend(extra.iter().cloned());
                        Value::Array(parameter)
                    };
                    let case = format!("{target} {key} {plain} {what}");
                    for turn in ["first", "again"] {
                        assert_eq!(
                            app.expand(with(json!({"name": "valueSet", "resource": value_set})))
                                .await,
                            expected,
                            "inline, {turn}: {case}"
                        );
                    }
                    let mut parameter = vec![
                        json!({"name": "url", "valueUri": url}),
                        json!({"name": "tx-resource", "resource": value_set}),
                    ];
                    parameter.extend(extra.iter().cloned());
                    assert_eq!(
                        app.expand(Value::Array(parameter)).await,
                        expected,
                        "tx-resource: {case}"
                    );
                    let stored_url = format!("{url}-stored");
                    app.import(
                        json!([{"resource": filtered(&stored_url, &base, forged.clone(), &[])}]),
                    )
                    .await;
                    for turn in ["first", "again"] {
                        assert_eq!(
                            app.expand(with(json!({"name": "url", "valueUri": stored_url})))
                                .await,
                            expected,
                            "stored, {turn}: {case}"
                        );
                    }
                    assert_eq!(
                        app.expand_url(&stored_url).await,
                        codes(selects),
                        "stored, in full afterwards: {case}"
                    );
                    if extra.is_empty() {
                        assert_eq!(
                            app.members(
                                &stored_url,
                                &base,
                                &["c1", "c2", "c3", "c4", "c5", "c6"],
                                &[]
                            )
                            .await,
                            codes(selects),
                            "$validate-code, stored: {case}"
                        );
                    }
                }
            }
        }
    }
}

/// A `regex` filter matches every value the supplements have for the
/// property, so those values bound the work: 100,000 are read, one more is
/// refused, whatever number of them match. The same on both stores.
async fn assert_regex_bound_counts_values_read(app: App) {
    let root = format!("http://example.org/regex-bound/{}", uuid::Uuid::new_v4());
    let base = format!("{root}/base");
    // One concept can hold many values, and the bound is on the values of
    // all the supplements a filter reads: five supplements of 20,000 values
    // are at the bound, a sixth with one value is over it. (One import per
    // supplement keeps each write short.)
    let part = |number: usize, values: usize| {
        json!({
            "resourceType": "CodeSystem", "url": format!("{root}/supp-{number}"),
            "version": "0.1.0", "status": "active", "content": "supplement",
            "supplements": base,
            "property": [{"code": "note", "type": "string"}],
            "concept": [{
                "code": "c1",
                "property": (0..values).map(|i| json!({
                    "code": "note",
                    "valueString": if number == 1 && i == 0 {
                        "match".to_string()
                    } else {
                        format!("v{number}-{i}")
                    }
                })).collect::<Vec<_>>()
            }]
        })
    };
    let asks = |through: usize| -> Vec<String> {
        (1..=through)
            .map(|number| format!("{root}/supp-{number}"))
            .collect()
    };
    let asking = |name: &str, filter: Value, through: usize| {
        let asked = asks(through);
        let asked: Vec<&str> = asked.iter().map(String::as_str).collect();
        json!({"resource": filtered(&format!("{root}/{name}"), &base, filter, &asked)})
    };
    app.import(json!([
        {"resource": {
            "resourceType": "CodeSystem", "url": base, "version": "1.0.0",
            "status": "active", "content": "complete", "caseSensitive": true,
            "concept": [{"code": "c1", "display": "One"}, {"code": "c2", "display": "Two"}]
        }}
    ]))
    .await;
    for number in 1..=5 {
        app.import(json!([{"resource": part(number, 20_000)}]))
            .await;
    }
    app.import(json!([
        {"resource": part(6, 1)},
        asking("vs-at", filter("note", "regex", "mat.*"), 5),
        asking("vs-over", filter("note", "regex", "mat.*"), 6),
        // The other operators do not read every value.
        asking("vs-over-equals", filter("note", "=", "match"), 6),
        asking("vs-over-exists", filter("note", "exists", "true"), 6)
    ]))
    .await;

    assert_eq!(
        app.expand_url(&format!("{root}/vs-at")).await,
        codes(&["c1"])
    );
    for name in ["vs-over-equals", "vs-over-exists"] {
        assert_eq!(
            app.expand_url(&format!("{root}/{name}")).await,
            codes(&["c1"]),
            "{name}"
        );
    }
    for path in ["/ValueSet/$expand", "/ValueSet/$validate-code"] {
        let (status, response) = app
            .post(
                path,
                json!({"resourceType": "Parameters", "parameter": [
                    {"name": "url", "valueUri": format!("{root}/vs-over")},
                    {"name": "system", "valueUri": base},
                    {"name": "code", "valueCode": "c1"}
                ]}),
            )
            .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{path}: {response}"
        );
        assert_eq!(
            response["issue"][0]["code"], "too-costly",
            "{path}: {response}"
        );
        let text = response["issue"][0]["details"]["text"]
            .as_str()
            .or_else(|| response["issue"][0]["diagnostics"].as_str())
            .unwrap_or_default();
        assert!(
            text.contains("would read more than 100000 values"),
            "{path}: {response}"
        );
    }
}

/// A filter on a supplement's property never selects a code in a reserved
/// code space, also when the supplement defines that code and gives it the
/// value: the filter reads the codes the code system defines.
async fn assert_reserved_codes_are_not_selected(app: App) {
    let system = "http://example.org/4139/reserving";
    let global = "http://example.org/4139/reserving-supplement";
    let mut stated = supplement(
        global,
        system,
        "band",
        &[("c1", "urgent"), ("X9", "urgent")],
    );
    stated["extension"] = json!([{"url": GLOBAL, "valueBoolean": true}]);
    stated["concept"][1]["display"] = json!("Local nine");
    app.import(json!([
        {"resource": {
            "resourceType": "CodeSystem", "url": system, "status": "active",
            "content": "complete", "caseSensitive": true,
            "extension": [{
                "url": "http://hl7.org/fhir/StructureDefinition/codesystem-reservedCodeSpace",
                "extension": [{"url": "reservedCodeSpace", "valueString": "X.+"}]
            }],
            "concept": [{"code": "c1"}, {"code": "c2"}]
        }},
        {"resource": stated},
    ]))
    .await;

    for (name, test) in [
        ("equal", filter("band", "=", "urgent")),
        ("exists", filter("band", "exists", "true")),
        ("regex", filter("band", "regex", "urg.*")),
        ("in", filter("band", "in", "urgent,other")),
    ] {
        let url = format!("http://example.org/4139/vs/reserving-{name}");
        let value_set = filtered(&url, system, test, &[]);
        assert_eq!(
            app.expand(json!([{"name": "valueSet", "resource": value_set.clone()}]))
                .await,
            codes(&["c1"]),
            "{name}, inline"
        );
        assert_eq!(
            app.expand(json!([
                {"name": "valueSet", "resource": value_set.clone()},
                {"name": "filter", "valueString": "X"}
            ]))
            .await,
            codes(&[]),
            "{name}, inline with a text filter"
        );
        app.import(json!([{"resource": value_set}])).await;
        assert_eq!(app.expand_url(&url).await, codes(&["c1"]), "{name}, stored");
        assert_eq!(
            app.members(&url, system, &["c1", "c2", "X9", "X10"], &[])
                .await,
            codes(&["c1"]),
            "{name}, validate-code"
        );
    }
}

/// Levels of value sets that import each other, and how many on each.
const LEVELS: usize = 4;
const WIDTH: usize = 6;
/// Rows a server of [`assert_shared_imports_are_evaluated_once`] may read for
/// one evaluation: enough to evaluate each of the 24 value sets for a few
/// combinations of supplements, far too few for each of the 1,296 paths.
const LADDER_ROWS: usize = 400;

/// [`ladder_of`] `LEVELS` levels of `WIDTH` value sets.
fn ladder(name: &str, leaf: &Value, asks: impl Fn(usize, usize) -> Vec<String>) -> Value {
    ladder_of(WIDTH, LEVELS, name, leaf, asks)
}

/// `levels` levels of `width` value sets, each importing all of the next
/// level, and `{name}-top` that imports the first. Those of the last level
/// hold `leaf`. `asks` gives what a value set asks for, by level (from 1) and
/// place.
fn ladder_of(
    width: usize,
    levels: usize,
    name: &str,
    leaf: &Value,
    asks: impl Fn(usize, usize) -> Vec<String>,
) -> Value {
    let level = |level: usize| -> Vec<String> {
        (0..width).map(|i| format!("{name}-{level}-{i}")).collect()
    };
    let value_set = |url: &str, include: Value, asks: Vec<String>| {
        json!({"resource": {
            "resourceType": "ValueSet", "url": url, "version": "1.0.0", "status": "active",
            "extension": asks.iter()
                .map(|asked| json!({"url": VALUESET_SUPPLEMENT, "valueCanonical": asked}))
                .chain([json!({"url": format!("{name}-note"), "valueString": "ladder"})])
                .collect::<Vec<_>>(),
            "compose": {"include": include}
        }})
    };
    let imports = |of: usize| -> Value {
        level(of)
            .into_iter()
            .map(|url| json!({"valueSet": [url]}))
            .collect()
    };
    let mut entries = vec![value_set(&format!("{name}-top"), imports(1), vec![])];
    for l in 1..=levels {
        for (i, url) in level(l).iter().enumerate() {
            let include = if l == levels {
                json!([leaf])
            } else {
                imports(l + 1)
            };
            entries.push(value_set(url, include, asks(l, i)));
        }
    }
    Value::Array(entries)
}

/// Value sets that share imports are evaluated once each, not once for every
/// path, while supplements that declare properties are stored: counted by the
/// rows read, on a server that allows [`LADDER_ROWS`].
async fn assert_shared_imports_are_evaluated_once(app: App) {
    let root = format!("http://example.org/ladder/{}", uuid::Uuid::new_v4());
    let base = format!("{root}/base");
    let other = format!("{root}/other");
    let supp = format!("{root}/supp");
    let second = format!("{root}/second");
    let unrelated = |i: usize| format!("{root}/unrelated-{i}");
    let entry = |resource: Value| json!({"resource": resource});
    let code_system = |url: &str| {
        json!({
            "resourceType": "CodeSystem", "url": url, "version": "1.0.0",
            "status": "active", "content": "complete", "caseSensitive": true,
            "concept": [{"code": "c1"}, {"code": "c2"}, {"code": "c3"}]
        })
    };
    let mut supplements = vec![
        entry(code_system(&base)),
        entry(code_system(&other)),
        entry(supplement(&supp, &base, "band", &[("c1", "urgent")])),
        entry(supplement(&second, &base, "band", &[("c2", "urgent")])),
    ];
    for i in 0..LEVELS * WIDTH {
        // Of the other code system, and of this one with another property.
        let (target, property) = if i % 2 == 0 {
            (&other, "band")
        } else {
            (&base, "tier")
        };
        supplements.push(entry(supplement(
            &unrelated(i),
            target,
            property,
            &[("c3", "urgent")],
        )));
    }
    app.import(json!(supplements)).await;

    let listed = json!({"system": base, "concept": [{"code": "c1"}]});
    let banded = json!({"system": base, "filter": [filter("band", "=", "urgent")]});
    let none = |_: usize, _: usize| Vec::new();
    let own = |level: usize, i: usize| vec![unrelated((level - 1) * WIDTH + i)];
    // The first level asks for the supplement; on the second, every other
    // value set asks for another one that declares the property too.
    let mixed = |level: usize, i: usize| match level {
        1 => vec![supp.clone()],
        2 if i % 2 == 0 => vec![second.clone()],
        _ => own(level, i),
    };
    let cases = [
        // No value set asks for a supplement, and none could read one.
        (
            "unrelated",
            ladder(&format!("{root}/unrelated-vs"), &listed, none),
            &["c1"][..],
        ),
        // Each asks for a stored supplement that no filter below it reads.
        (
            "own",
            ladder(&format!("{root}/own-vs"), &listed, own),
            &["c1"],
        ),
        // The filters could read one, and nobody asks for it.
        (
            "unasked",
            ladder(&format!("{root}/unasked-vs"), &banded, own),
            &[],
        ),
        // The filters read one, the same or not on different paths.
        (
            "mixed",
            ladder(&format!("{root}/mixed-vs"), &banded, mixed),
            &["c1", "c2"],
        ),
    ];
    for (name, entries, expected) in cases {
        app.import(entries).await;
        let top = format!("{root}/{name}-vs-top");
        // `$validate-code` first: it finds no stored expansion then.
        assert_eq!(
            app.members(&top, &base, &["c1", "c2", "c3"], &[]).await,
            codes(expected),
            "$validate-code {name}"
        );
        assert_eq!(
            app.expand_url(&top).await,
            codes(expected),
            "$expand {name}"
        );
        // Nothing is stored for a value set in the request, and the PostgreSQL
        // server keeps no expansion in memory for it.
        let first: Value = (0..WIDTH)
            .map(|i| json!({"valueSet": [format!("{root}/{name}-vs-1-{i}")]}))
            .collect();
        assert_eq!(
            app.expand(json!([{"name": "valueSet", "resource": {
                "resourceType": "ValueSet", "status": "active", "compose": {"include": first}
            }}]))
            .await,
            codes(expected),
            "$expand {name}, inline"
        );
    }
}

/// Value sets that each ask for a supplement of their own, which the filters
/// on the last level all read, are evaluated once for each path. A request
/// with too many paths is refused; one with fewer is answered in full.
async fn assert_too_many_supplement_selections_are_refused(app: App) {
    // (value sets on a level, levels, whether the request is answered)
    for (width, levels, answered) in [(20, 1, true), (20, 2, true), (20, 3, false), (12, 4, false)]
    {
        let case = format!("{width} x {levels}");
        let root = format!("http://example.org/selections/{}", uuid::Uuid::new_v4());
        let base = format!("{root}/base");
        let supp = |level: usize, i: usize| format!("{root}/supp-{}", (level - 1) * width + i);
        let all: Vec<String> = (0..width * levels).map(|i| format!("c{i:03}")).collect();
        let mut entries = vec![json!({"resource": {
            "resourceType": "CodeSystem", "url": base, "version": "1.0.0",
            "status": "active", "content": "complete", "caseSensitive": true,
            "concept": all.iter().map(|code| json!({"code": code})).collect::<Vec<_>>()
        }})];
        for (i, code) in all.iter().enumerate() {
            let url = supp(i / width + 1, i % width);
            let resource = supplement(&url, &base, "band", &[(code, "urgent")]);
            entries.push(json!({"resource": resource}));
        }
        app.import(json!(entries)).await;
        let leaf = json!({"system": base, "filter": [filter("band", "=", "urgent")]});
        let name = format!("{root}/vs");
        let value_sets = ladder_of(width, levels, &name, &leaf, |l, i| vec![supp(l, i)]);
        app.import(value_sets).await;

        let top = format!("{name}-top");
        let validate = json!([
            {"name": "url", "valueUri": top},
            {"name": "system", "valueUri": base},
            {"name": "code", "valueCode": all[0]}
        ]);
        let expand = json!([{"name": "url", "valueUri": top}]);
        // The same with a small code system in the request that no value set
        // uses, and in a value set that does use it.
        let supplied = json!({"name": "tx-resource", "resource": {
            "resourceType": "CodeSystem", "url": format!("{root}/supplied"), "version": "1.0.0",
            "status": "active", "content": "complete", "concept": [{"code": "x"}]}});
        // The value sets on the first level, as deep as `top` has them.
        let mut include: Vec<Value> = (0..width)
            .map(|i| json!({"valueSet": [format!("{name}-1-{i}")]}))
            .collect();
        include.push(json!({"system": format!("{root}/supplied")}));
        let beside = json!({"name": "valueSet", "resource": {
            "resourceType": "ValueSet", "status": "active", "compose": {"include": include}}});
        let with = |parameter: &Value| {
            let mut parameter = parameter.as_array().unwrap().clone();
            parameter.push(supplied.clone());
            Value::Array(parameter)
        };
        let validate_beside = json!([beside, supplied, validate[1], validate[2]]);
        for (operation, parameter) in [
            ("$validate-code", with(&validate)),
            ("$expand", with(&expand)),
            ("$validate-code", validate_beside),
            ("$expand", json!([beside, supplied])),
            ("$validate-code", validate),
            ("$expand", expand),
        ] {
            let (status, body) = app
                .post(
                    &format!("/ValueSet/{operation}"),
                    json!({"resourceType": "Parameters", "parameter": parameter}),
                )
                .await;
            if answered {
                assert_eq!(status, StatusCode::OK, "{operation} {case}: {body}");
                if operation == "$validate-code" {
                    assert!(
                        body.to_string().contains(r#""valueBoolean":true"#),
                        "{body}"
                    );
                } else {
                    let found = body["expansion"]["contains"].as_array().unwrap();
                    let supplied = found.iter().filter(|c| c["code"] == "x").count();
                    assert_eq!(found.len(), all.len() + supplied, "{case}: {body}");
                }
            } else {
                assert_eq!(
                    status,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "{operation} {case}: {body}"
                );
                assert_eq!(
                    body["issue"][0]["code"], "too-costly",
                    "{operation} {case}: {body}"
                );
                // By the bound on repeated evaluations, not the one on rows.
                assert!(
                    body.to_string().contains("selections of supplements"),
                    "{operation} {case}: {body}"
                );
            }
        }
        if answered {
            assert_eq!(app.expand_url(&top).await, all, "{case}");
        }
    }
}

/// The value sets that use a supplied code system are put together in the
/// request and what they import is asked of the store for each of them. What
/// the store then evaluates again for other supplements is bounded as in one
/// expansion.
async fn assert_selections_beside_a_supplied_code_system_are_bounded(app: App) {
    const PARENTS: usize = 40;
    for (leaves, answered) in [(20, true), (100, false)] {
        let root = format!("http://example.org/parts/{}", uuid::Uuid::new_v4());
        let base = format!("{root}/base");
        let supp = |i: usize| format!("{root}/supp-{i}");
        let all: Vec<String> = (0..PARENTS).map(|i| format!("c{i:03}")).collect();
        let concepts: Vec<Value> = all.iter().map(|code| json!({"code": code})).collect();
        let mut entries = vec![json!({"resource": {
            "resourceType": "CodeSystem", "url": base, "version": "1.0.0", "status": "active",
            "content": "complete", "caseSensitive": true, "concept": concepts}})];
        for (i, code) in all.iter().enumerate() {
            let resource = supplement(&supp(i), &base, "band", &[(code, "urgent")]);
            entries.push(json!({"resource": resource}));
        }
        app.import(json!(entries)).await;

        let supplied = format!("{root}/supplied");
        for uses_supplied in [false, true] {
            let mut parameter = vec![json!({"name": "url", "valueUri": format!("{root}/top")})];
            let mut send = |resource: Value| {
                parameter.push(json!({"name": "tx-resource", "resource": resource}));
            };
            let value_set = |name: String, include: Vec<Value>| {
                json!({"resourceType": "ValueSet", "url": format!("{root}/{name}"),
                       "status": "active", "compose": {"include": include}})
            };
            let import = |name: String| json!({"valueSet": [format!("{root}/{name}")]});
            let parents = (0..PARENTS).map(|i| import(format!("parent-{i}")));
            send(value_set("top".into(), parents.collect()));
            for i in 0..PARENTS {
                let mut include: Vec<Value> = (0..leaves)
                    .map(|leaf| import(format!("leaf-{leaf}")))
                    .collect();
                if uses_supplied {
                    include.push(json!({"system": supplied}));
                }
                let mut parent = value_set(format!("parent-{i}"), include);
                parent["extension"] =
                    json!([{"url": VALUESET_SUPPLEMENT, "valueCanonical": supp(i)}]);
                send(parent);
            }
            for leaf in 0..leaves {
                let include = json!({"system": base, "filter": [filter("band", "=", "urgent")]});
                send(value_set(format!("leaf-{leaf}"), vec![include]));
            }
            if uses_supplied {
                send(
                    json!({"resourceType": "CodeSystem", "url": supplied, "version": "1.0.0",
                            "status": "active", "content": "complete",
                            "concept": [{"code": "x"}]}),
                );
            }
            let (status, body) = app
                .post(
                    "/ValueSet/$expand",
                    json!({"resourceType": "Parameters", "parameter": parameter}),
                )
                .await;
            let case = format!("{leaves} leaves, supplied: {uses_supplied}");
            if answered {
                assert_eq!(status, StatusCode::OK, "{case}: {body}");
                let found = body["expansion"]["contains"].as_array().unwrap().len();
                assert_eq!(
                    found,
                    PARENTS + usize::from(uses_supplied),
                    "{case}: {body}"
                );
            } else {
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{case}: {body}");
                assert!(
                    body.to_string().contains("selections of supplements"),
                    "{case}: {body}"
                );
            }
        }
    }
}

/// One value set imported where different supplements are asked for, in one
/// request: each import gives the codes of its own place, whichever comes
/// first and whether or not the server holds a stored expansion of it.
async fn assert_paths_with_other_supplements_differ(app: App) {
    let root = format!("http://example.org/paths/{}", uuid::Uuid::new_v4());
    let base = format!("{root}/base");
    let vs = |name: &str| format!("{root}/vs-{name}");
    let supp = |name: &str| format!("{root}/supp-{name}");
    let entry = |resource: Value| json!({"resource": resource});
    let importing = |name: &str, import: &str, asks: &[String]| {
        entry(json!({
            "resourceType": "ValueSet", "url": vs(name), "version": "1.0.0",
            "status": "active",
            "extension": asks.iter()
                .map(|asked| json!({"url": VALUESET_SUPPLEMENT, "valueCanonical": asked}))
                .chain([json!({"url": format!("{root}/note"), "valueString": "x"})])
                .collect::<Vec<_>>(),
            "compose": {"include": [{"valueSet": [vs(import)]}]}
        }))
    };
    app.import(json!([
        entry(json!({
            "resourceType": "CodeSystem", "url": base, "version": "1.0.0",
            "status": "active", "content": "complete", "caseSensitive": true,
            "property": [{"code": "band", "type": "code"}],
            "concept": [
                {"code": "c1"}, {"code": "c2"}, {"code": "c4"}, {"code": "c5"},
                {"code": "c3", "property": [{"code": "band", "valueCode": "urgent"}]}
            ]
        })),
        entry(supplement(&supp("one"), &base, "band", &[("c1", "urgent")])),
        entry(supplement(&supp("two"), &base, "band", &[("c2", "urgent")])),
        entry(supplement(&supp("off"), &base, "tier", &[("c4", "urgent")])),
        // The code system gives `c3` the value, so that this value set has a
        // stored expansion once it was expanded by itself.
        entry(filtered(
            &vs("shared"),
            &base,
            filter("band", "=", "urgent"),
            &[]
        )),
        importing("between", "shared", &[]),
        importing("plain", "between", &[]),
        importing("one", "between", &[supp("one")]),
        importing("two", "between", &[supp("two")]),
        importing("both", "between", &[supp("two"), supp("one")]),
        importing("off", "between", &[supp("off")])
    ]))
    .await;
    let places: [(&str, &[&str]); 5] = [
        ("plain", &["c3"]),
        ("one", &["c1", "c3"]),
        ("two", &["c2", "c3"]),
        ("both", &["c1", "c2", "c3"]),
        ("off", &["c3"]),
    ];
    for stored in [false, true] {
        if stored {
            for name in ["shared", "between"] {
                assert_eq!(app.expand_url(&vs(name)).await, codes(&["c3"]), "{name}");
            }
        }
        for (first, first_codes) in places {
            for (second, second_codes) in places {
                let compose = |include: Value, exclude: Value| {
                    json!([{"name": "valueSet", "resource": {
                        "resourceType": "ValueSet", "status": "active",
                        // The second round is not answered from the first.
                        "name": format!("Stored-{stored}"),
                        "compose": {"include": include, "exclude": exclude}
                    }}])
                };
                let refer = |name: &str| json!({"valueSet": [vs(name)]});
                let case = format!("{first}, {second}, stored: {stored}");
                let pick = |keep: &dyn Fn(&&str) -> bool| -> Vec<String> {
                    let all = ["c1", "c2", "c3", "c4", "c5"];
                    codes(&all.into_iter().filter(keep).collect::<Vec<_>>())
                };
                // In both, in either, and in the first only.
                assert_eq!(
                    app.expand(compose(
                        json!([{"valueSet": [vs(first), vs(second)]}]),
                        json!([])
                    ))
                    .await,
                    pick(&|c| first_codes.contains(c) && second_codes.contains(c)),
                    "in both: {case}"
                );
                assert_eq!(
                    app.expand(compose(json!([refer(first), refer(second)]), json!([])))
                        .await,
                    pick(&|c| first_codes.contains(c) || second_codes.contains(c)),
                    "in either: {case}"
                );
                assert_eq!(
                    app.expand(compose(json!([refer(first)]), json!([refer(second)])))
                        .await,
                    pick(&|c| first_codes.contains(c) && !second_codes.contains(c)),
                    "in the first only: {case}"
                );
            }
        }
    }
}

/// Of two stored versions of a supplement the server reads the one it
/// prefers: one with concepts before a later one without.
async fn assert_the_populated_version_of_a_supplement_is_read(app: App) {
    let root = format!("http://example.org/versions/{}", uuid::Uuid::new_v4());
    let base = format!("{root}/base");
    let version = |name: &str, version: &str, values: &[(&str, &str)]| {
        let mut supp = supplement(&format!("{root}/{name}"), &base, name, values);
        supp["version"] = json!(version);
        supp["extension"] = json!([{"url": GLOBAL, "valueBoolean": true}]);
        json!({"resource": supp})
    };
    let mut entries = vec![
        json!({"resource": {
            "resourceType": "CodeSystem", "url": base, "version": "1.0.0",
            "status": "active", "content": "complete", "caseSensitive": true,
            "concept": [{"code": "c1"}, {"code": "c2"}]
        }}),
        version("band", "1", &[("c1", "x")]),
        version("band", "2", &[]),
        version("tier", "1", &[("c1", "x")]),
        version("tier", "2", &[("c2", "x")]),
    ];
    for name in ["band", "tier"] {
        let url = format!("{root}/vs-{name}");
        entries.push(json!({
            "resource": filtered(&url, &base, filter(name, "=", "x"), &[])
        }));
    }
    app.import(json!(entries)).await;
    for (name, expected) in [("band", "c1"), ("tier", "c2")] {
        let url = format!("{root}/vs-{name}");
        assert_eq!(app.expand_url(&url).await, codes(&[expected]), "{name}");
    }
}

/// When the version of a supplement in use goes, or stops declaring
/// properties, an older stored version is read instead. A value set that
/// imports one with a filter then has other codes, also when its expansion
/// was stored before.
async fn assert_an_older_supplement_version_takes_over(app: App) {
    for change in ["delete", "put", "put-complete", "import"] {
        let root = format!("http://example.org/fallback/{change}");
        let base = format!("{root}/base");
        let version = |version: &str, property: &str, values: &[(&str, &str)]| {
            let mut supp = supplement(&format!("{root}/supp"), &base, property, values);
            supp["id"] = json!(format!("fallback-{change}-{version}"));
            supp["version"] = json!(version);
            supp["extension"] = json!([{"url": GLOBAL, "valueBoolean": true}]);
            supp
        };
        let second = version("2", "other", &[("c2", "x")]);
        let vs = format!("{root}/vs");
        let importing = format!("{root}/importing");
        app.import(json!([
            {"resource": {
                "resourceType": "CodeSystem", "url": base, "version": "1.0.0",
                "status": "active", "content": "complete", "caseSensitive": true,
                "property": [{"code": "kind", "type": "code"}],
                "concept": [
                    {"code": "c1", "property": [{"code": "kind", "valueCode": "a"}]},
                    {"code": "c2"}, {"code": "c3"}
                ]
            }},
            {"resource": filtered(&vs, &base, filter("kind", "=", "a"), &[])},
            {"resource": {
                "resourceType": "ValueSet", "url": importing, "version": "1.0.0",
                "status": "active", "compose": {"include": [{"valueSet": [vs]}]}
            }}
        ]))
        .await;
        for supp in [version("1", "kind", &[("c3", "a")]), second.clone()] {
            if change == "import" {
                // An import does not replace what was written through REST.
                app.import(json!([{"resource": supp}])).await;
                continue;
            }
            let path = format!("/CodeSystem/{}", supp["id"].as_str().unwrap());
            let status = app.put(&path, &supp).await;
            assert!(status.is_success(), "{change}: {status}");
        }
        for url in [&vs, &importing] {
            assert_eq!(app.expand_url(url).await, codes(&["c1"]), "{change}");
        }

        let path = format!("/CodeSystem/fallback-{change}-2");
        let mut without = second;
        without.as_object_mut().unwrap().remove("property");
        without["concept"] = json!([{"code": "c2"}]);
        match change {
            "delete" => {
                let status = app.delete(&path).await;
                assert!(status.is_success(), "{change}: {status}");
            }
            "import" => app.import(json!([{"resource": without}])).await,
            _ => {
                if change == "put-complete" {
                    without["content"] = json!("complete");
                    without.as_object_mut().unwrap().remove("supplements");
                }
                let status = app.put(&path, &without).await;
                assert!(status.is_success(), "{change}: {status}");
            }
        }
        for url in [&vs, &importing] {
            assert_eq!(
                app.expand_url(url).await,
                codes(&["c1", "c3"]),
                "{change}: {url}"
            );
            assert_eq!(
                app.members(url, &base, &["c1", "c2", "c3"], &[]).await,
                codes(&["c1", "c3"]),
                "$validate-code {change}: {url}"
            );
        }
    }
}

/// What a test reads from the database itself.
enum Rows {
    #[cfg(feature = "sqlite")]
    Sqlite(std::path::PathBuf),
    #[cfg(feature = "postgres")]
    Postgres(String),
}

impl Rows {
    /// Rows of stored expansions, of every value set.
    async fn stored_expansions(&self) -> i64 {
        let sql = "SELECT COUNT(*) FROM value_set_expansions";
        match self {
            #[cfg(feature = "sqlite")]
            Self::Sqlite(path) => rusqlite::Connection::open(path)
                .and_then(|db| db.query_row(sql, [], |row| row.get(0)))
                .expect("count stored expansions"),
            #[cfg(feature = "postgres")]
            Self::Postgres(url) => {
                let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
                    .await
                    .expect("connect");
                tokio::spawn(connection);
                client
                    .query_one(sql, &[])
                    .await
                    .expect("count stored expansions")
                    .get(0)
            }
        }
    }
}

/// Writing a supplement again as it is stored keeps the stored expansions;
/// any other write of it drops them.
async fn assert_an_identical_put_keeps_stored_expansions(app: App, rows: Rows) {
    let root = "http://example.org/identical-put";
    let base = format!("{root}/base");
    let value_set = format!("{root}/vs");
    app.import(json!([
        {"resource": {
            "resourceType": "CodeSystem", "url": base, "version": "1.0.0",
            "status": "active", "content": "complete", "caseSensitive": true,
            "concept": [{"code": "c1"}, {"code": "c2"}]
        }},
        {"resource": {
            "resourceType": "ValueSet", "url": value_set, "version": "1.0.0",
            "status": "active", "compose": {"include": [{"system": base}]}
        }}
    ]))
    .await;
    let mut supp = supplement(&format!("{root}/supp"), &base, "score", &[]);
    supp["id"] = json!("identical-put-supp");
    supp["property"] = json!([{"code": "score", "type": "decimal"}]);
    supp["concept"] = json!([
        {"code": "c1", "property": [{"code": "score", "valueDecimal": 1.0}]}
    ]);
    supp["meta"] = json!({"source": "http://example.org/a"});
    let put = async |resource: &Value| {
        let status = app.put("/CodeSystem/identical-put-supp", resource).await;
        assert!(status.is_success(), "PUT: {status}");
    };
    let expand = async || {
        assert_eq!(app.expand_url(&value_set).await, codes(&["c1", "c2"]));
        assert_eq!(rows.stored_expansions().await, 2);
    };

    put(&supp).await;
    expand().await;
    put(&supp).await;
    assert_eq!(rows.stored_expansions().await, 2, "written again");
    // The version a client read back and sends is the server's, too.
    let mut read_back = supp.clone();
    read_back["meta"]["versionId"] = json!("1");
    read_back["meta"]["lastUpdated"] = json!("2026-12-28T00:00:00Z");
    put(&read_back).await;
    assert_eq!(rows.stored_expansions().await, 2, "written as read");

    let mut changed = supp.clone();
    changed["meta"]["source"] = json!("http://example.org/b");
    put(&changed).await;
    assert_eq!(rows.stored_expansions().await, 0, "other meta content");
    expand().await;
    changed["concept"][0]["property"][0]["valueDecimal"] = json!(2.0);
    put(&changed).await;
    assert_eq!(rows.stored_expansions().await, 0, "another property value");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn shared_imports_are_evaluated_once_sqlite() {
    let app = common::TestApp::with_max_compose_rows(LADDER_ROWS);
    assert_shared_imports_are_evaluated_once(App::Sqlite(app)).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn shared_imports_are_evaluated_once_postgres() {
    let app = common::TestAppPg::with_max_compose_rows(LADDER_ROWS).await;
    assert_shared_imports_are_evaluated_once(App::Postgres(app)).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn too_many_supplement_selections_are_refused_sqlite() {
    let app = App::Sqlite(common::TestApp::new());
    assert_too_many_supplement_selections_are_refused(app).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn too_many_supplement_selections_are_refused_postgres() {
    let app = App::Postgres(common::TestAppPg::new().await);
    assert_too_many_supplement_selections_are_refused(app).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn paths_with_other_supplements_differ_sqlite() {
    assert_paths_with_other_supplements_differ(App::Sqlite(common::TestApp::new())).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn paths_with_other_supplements_differ_postgres() {
    assert_paths_with_other_supplements_differ(App::Postgres(common::TestAppPg::new().await)).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn the_populated_version_of_a_supplement_is_read_sqlite() {
    let app = App::Sqlite(common::TestApp::new());
    assert_the_populated_version_of_a_supplement_is_read(app).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn the_populated_version_of_a_supplement_is_read_postgres() {
    let app = App::Postgres(common::TestAppPg::new().await);
    assert_the_populated_version_of_a_supplement_is_read(app).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn an_older_supplement_version_takes_over_sqlite() {
    let app = App::Sqlite(common::TestApp::with_resource_store());
    assert_an_older_supplement_version_takes_over(app).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn an_older_supplement_version_takes_over_postgres() {
    // Another test on the same database could drop the stored expansions.
    let app = App::Postgres(common::TestAppPg::new_isolated().await);
    assert_an_older_supplement_version_takes_over(app).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn an_identical_put_keeps_stored_expansions_sqlite() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("hts.db");
    let app = common::TestApp::with_resource_store_at(&path, |backend| backend);
    assert_an_identical_put_keeps_stored_expansions(App::Sqlite(app), Rows::Sqlite(path)).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn an_identical_put_keeps_stored_expansions_postgres() {
    // Counts the rows of the whole database.
    let (app, url) = common::TestAppPg::new_isolated_with_url().await;
    assert_an_identical_put_keeps_stored_expansions(App::Postgres(app), Rows::Postgres(url)).await;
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

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn forged_marks_are_ignored_sqlite() {
    assert_forged_marks_are_ignored(App::Sqlite(common::TestApp::with_resource_store())).await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn forged_marks_are_ignored_postgres() {
    assert_forged_marks_are_ignored(App::Postgres(common::TestAppPg::new_isolated().await)).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn regex_bound_counts_values_read_sqlite() {
    assert_regex_bound_counts_values_read(App::Sqlite(common::TestApp::with_resource_store()))
        .await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn regex_bound_counts_values_read_postgres() {
    assert_regex_bound_counts_values_read(App::Postgres(common::TestAppPg::new_isolated().await))
        .await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn reserved_codes_are_not_selected_sqlite() {
    assert_reserved_codes_are_not_selected(App::Sqlite(common::TestApp::with_resource_store()))
        .await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn reserved_codes_are_not_selected_postgres() {
    assert_reserved_codes_are_not_selected(App::Postgres(common::TestAppPg::new_isolated().await))
        .await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn selections_beside_a_supplied_code_system_are_bounded_sqlite() {
    let app = App::Sqlite(common::TestApp::new());
    assert_selections_beside_a_supplied_code_system_are_bounded(app).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn selections_beside_a_supplied_code_system_are_bounded_postgres() {
    let app = App::Postgres(common::TestAppPg::new().await);
    assert_selections_beside_a_supplied_code_system_are_bounded(app).await;
}

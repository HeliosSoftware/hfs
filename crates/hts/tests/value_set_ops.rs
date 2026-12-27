//! Integration tests for ValueSet operations:
//!   `POST /ValueSet/$expand`
//!   `POST /ValueSet/$validate-code`

mod common;

use axum::http::StatusCode;
use common::{TestApp, bundles};

// ── $expand ───────────────────────────────────────────────────────────────────

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn expand_returns_all_included_codes() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;

    let req = TestApp::params(&[("url", "valueUri", bundles::LIMBS_VS_URL)]);
    let (status, body) = app.post_fhir("/ValueSet/$expand", req).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["resourceType"], "ValueSet");

    let contains = body["expansion"]["contains"]
        .as_array()
        .expect("expected expansion.contains array");

    // The ValueSet includes limb, arm, leg — 3 codes
    assert_eq!(
        contains.len(),
        3,
        "expected 3 codes in expansion, got: {body}"
    );

    let codes: Vec<&str> = contains.iter().filter_map(|e| e["code"].as_str()).collect();

    assert!(codes.contains(&"limb"), "expected 'limb' in expansion");
    assert!(codes.contains(&"arm"), "expected 'arm' in expansion");
    assert!(codes.contains(&"leg"), "expected 'leg' in expansion");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn expand_unknown_value_set_returns_404() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;

    let req = TestApp::params(&[("url", "valueUri", "http://hts.test/vs/no-such-vs")]);
    let (status, _body) = app.post_fhir("/ValueSet/$expand", req).await;

    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn expand_with_count_limits_results() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;

    // Request only 1 result
    let body = serde_json::json!({
        "resourceType": "Parameters",
        "parameter": [
            {"name": "url",   "valueUri": bundles::LIMBS_VS_URL},
            {"name": "count", "valueInteger": 1}
        ]
    })
    .to_string();

    let (status, resp) = app.post_fhir("/ValueSet/$expand", body).await;
    assert_eq!(status, StatusCode::OK, "{resp}");

    let contains = resp["expansion"]["contains"]
        .as_array()
        .expect("expected expansion.contains");

    assert_eq!(contains.len(), 1, "expected exactly 1 code with count=1");
}

// ── Default hierarchical expansion (is-a CodeSystems) ──────────────────────────

/// A CodeSystem declaring `hierarchyMeaning = "is-a"` with a real parent/child
/// tree. Used to exercise the default-nesting behaviour pinned by the IG
/// `version/vs-expand-versionless` fixture.
#[cfg(feature = "sqlite")]
const ISA_HIERARCHY_BUNDLE: &str = r#"{
  "resourceType": "Bundle",
  "type": "collection",
  "entry": [
    { "resource": {
        "resourceType": "CodeSystem",
        "id": "isa-cs",
        "url": "http://hts.test/isa",
        "version": "1.0",
        "status": "active",
        "content": "complete",
        "hierarchyMeaning": "is-a",
        "concept": [
          { "code": "parent", "display": "Parent",
            "concept": [
              { "code": "child1", "display": "Child 1" },
              { "code": "child2", "display": "Child 2" }
            ]
          },
          { "code": "sibling", "display": "Sibling" }
        ]
    }}
  ]
}"#;

/// When the request omits both `excludeNested` and `hierarchical` and the inline
/// ValueSet wholly includes an is-a CodeSystem, the expansion nests children
/// under their parent (FHIR default; IG `version/vs-expand-versionless`).
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn expand_is_a_codesystem_nests_by_default() {
    let app = TestApp::new();
    app.import_bundle_ok(ISA_HIERARCHY_BUNDLE).await;

    let req = r#"{"resourceType":"Parameters","parameter":[
      {"name":"valueSet","resource":{"resourceType":"ValueSet","url":"http://hts.test/vs/isa-all","status":"active","compose":{"include":[{"system":"http://hts.test/isa"}]}}}
    ]}"#;
    let (status, body) = app.post_fhir("/ValueSet/$expand", req).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let top = body["expansion"]["contains"].as_array().unwrap();
    let top_codes: Vec<&str> = top.iter().filter_map(|c| c["code"].as_str()).collect();
    assert_eq!(
        top_codes,
        vec!["parent", "sibling"],
        "expected only top-level codes at root, got {body}"
    );
    assert_eq!(body["expansion"]["total"], 4, "total counts all 4 concepts");

    let parent = top.iter().find(|c| c["code"] == "parent").unwrap();
    let children: Vec<&str> = parent["contains"]
        .as_array()
        .expect("parent should nest its children")
        .iter()
        .filter_map(|c| c["code"].as_str())
        .collect();
    assert_eq!(children, vec!["child1", "child2"]);
}

/// `excludeNested=true` keeps the same is-a CodeSystem expansion FLAT.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn expand_is_a_codesystem_flat_with_exclude_nested() {
    let app = TestApp::new();
    app.import_bundle_ok(ISA_HIERARCHY_BUNDLE).await;

    let req = r#"{"resourceType":"Parameters","parameter":[
      {"name":"excludeNested","valueBoolean":true},
      {"name":"valueSet","resource":{"resourceType":"ValueSet","url":"http://hts.test/vs/isa-all","status":"active","compose":{"include":[{"system":"http://hts.test/isa"}]}}}
    ]}"#;
    let (status, body) = app.post_fhir("/ValueSet/$expand", req).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let top = body["expansion"]["contains"].as_array().unwrap();
    assert_eq!(
        top.len(),
        4,
        "flat list should hold all 4 codes, got {body}"
    );
    assert!(
        top.iter().all(|c| c.get("contains").is_none()),
        "excludeNested=true must not nest: {body}"
    );
}

/// An include carrying an `is-a` filter designates a hierarchy subtree, so an
/// unpaged expansion of it nests by default (IG `search/search-filter-yes`).
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn expand_is_a_filter_nests_by_default() {
    let app = TestApp::new();
    app.import_bundle_ok(ISA_HIERARCHY_BUNDLE).await;

    let (status, body) = app
        .post_fhir("/ValueSet/$expand", isa_filter_expand(&[]))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let top = body["expansion"]["contains"].as_array().unwrap();
    let top_codes: Vec<&str> = top.iter().filter_map(|c| c["code"].as_str()).collect();
    assert_eq!(
        top_codes,
        vec!["parent"],
        "an is-a filter should nest its matches under the filter root, got {body}"
    );

    let children: Vec<&str> = top[0]["contains"]
        .as_array()
        .expect("parent should nest its children")
        .iter()
        .filter_map(|c| c["code"].as_str())
        .collect();
    assert_eq!(children, vec!["child1", "child2"]);
}

/// Paging suppresses the is-a-filter default nesting. Tree mode returns the whole
/// subtree and ignores `count`/`offset`, so a paged request must stay flat and
/// honour `count` — otherwise `count=10` over a SNOMED root reads ~10^5 concepts
/// and returns all of them (regression guard for issue #227).
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn expand_is_a_filter_stays_flat_when_paged() {
    let app = TestApp::new();
    app.import_bundle_ok(ISA_HIERARCHY_BUNDLE).await;

    let req = isa_filter_expand(&[r#"{"name":"count","valueInteger":2}"#]);
    let (status, body) = app.post_fhir("/ValueSet/$expand", req).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let top = body["expansion"]["contains"].as_array().unwrap();
    assert_eq!(top.len(), 2, "count=2 must cap the expansion, got {body}");
    assert!(
        top.iter().all(|c| c.get("contains").is_none()),
        "a paged expansion must stay flat: {body}"
    );
}

/// Unlike paging, a text `filter` does NOT suppress the default nesting: the IG
/// `search/search-filter-yes` fixture filters on `"data"` and still expects the
/// matches nested under `data-exchange`. Mirrors that fixture locally.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn expand_is_a_filter_with_text_filter_still_nests() {
    let app = TestApp::new();
    app.import_bundle_ok(DATA_EXCHANGE_BUNDLE).await;

    let req = r#"{"resourceType":"Parameters","parameter":[
      {"name":"filter","valueString":"data"},
      {"name":"valueSet","resource":{"resourceType":"ValueSet","url":"http://hts.test/vs/de-filter","status":"active",
        "compose":{"include":[{"system":"http://hts.test/search",
          "filter":[{"property":"code","op":"is-a","value":"data-exchange"}]}]}}}
    ]}"#;
    let (status, body) = app.post_fhir("/ValueSet/$expand", req).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let top = body["expansion"]["contains"].as_array().unwrap();
    let top_codes: Vec<&str> = top.iter().filter_map(|c| c["code"].as_str()).collect();
    assert_eq!(
        top_codes,
        vec!["data-exchange"],
        "a text-filtered subsumption expansion should still nest, got {body}"
    );

    let children: Vec<&str> = top[0]["contains"]
        .as_array()
        .expect("data-exchange should nest its children")
        .iter()
        .filter_map(|c| c["code"].as_str())
        .collect();
    assert_eq!(
        children,
        vec!["data-exchange1", "data-exchange2", "data-exchange3"]
    );
}

/// Mirrors the IG `search` CodeSystem: a `data-exchange` root whose three
/// children all match the text filter `"data"`.
#[cfg(feature = "sqlite")]
const DATA_EXCHANGE_BUNDLE: &str = r#"{
  "resourceType": "Bundle",
  "type": "collection",
  "entry": [
    { "resource": {
        "resourceType": "CodeSystem",
        "id": "search-cs",
        "url": "http://hts.test/search",
        "version": "1.0",
        "status": "active",
        "content": "complete",
        "hierarchyMeaning": "is-a",
        "concept": [
          { "code": "data-exchange", "display": "Data Exchange",
            "concept": [
              { "code": "data-exchange1", "display": "Data Exchange1" },
              { "code": "data-exchange2", "display": "Data Exchange2" },
              { "code": "data-exchange3", "display": "Data Exchange3" }
            ]
          }
        ]
    }}
  ]
}"#;

/// `$expand` of an inline compose whose only include carries `is-a parent` over
/// [`ISA_HIERARCHY_BUNDLE`], plus any `extra` Parameters entries.
#[cfg(feature = "sqlite")]
fn isa_filter_expand(extra: &[&str]) -> String {
    let mut parameter = extra.to_vec();
    parameter.push(
        r#"{"name":"valueSet","resource":{"resourceType":"ValueSet","url":"http://hts.test/vs/isa-filter","status":"active",
             "compose":{"include":[{"system":"http://hts.test/isa",
               "filter":[{"property":"concept","op":"is-a","value":"parent"}]}]}}}"#,
    );
    format!(
        r#"{{"resourceType":"Parameters","parameter":[{}]}}"#,
        parameter.join(",")
    )
}

// ── $validate-code (ValueSet) ─────────────────────────────────────────────────

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn vs_validate_code_included_code_returns_true() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;

    let req = TestApp::params(&[
        ("url", "valueUri", bundles::LIMBS_VS_URL),
        ("code", "valueCode", "arm"),
        ("system", "valueUri", bundles::ANATOMY_CS_URL),
    ]);
    let (status, body) = app.post_fhir("/ValueSet/$validate-code", req).await;

    assert_eq!(status, StatusCode::OK, "{body}");

    let result = body["parameter"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "result")
        .and_then(|p| p["valueBoolean"].as_bool())
        .expect("expected result parameter");

    assert!(result, "'arm' should be in the limbs ValueSet");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn vs_validate_code_excluded_code_returns_false() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;

    // 'head' is NOT in the limbs ValueSet (which only includes limb, arm, leg)
    let req = TestApp::params(&[
        ("url", "valueUri", bundles::LIMBS_VS_URL),
        ("code", "valueCode", "head"),
        ("system", "valueUri", bundles::ANATOMY_CS_URL),
    ]);
    let (status, body) = app.post_fhir("/ValueSet/$validate-code", req).await;

    assert_eq!(status, StatusCode::OK, "{body}");

    let result = body["parameter"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "result")
        .and_then(|p| p["valueBoolean"].as_bool())
        .expect("expected result parameter");

    assert!(!result, "'head' should NOT be in the limbs ValueSet");
}

/// A `url|version` canonical, as profile bindings carry it, resolves the same
/// stored ValueSet as `url` plus `valueSetVersion`; an unknown version does not.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn vs_validate_code_accepts_a_versioned_canonical_url() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;
    let result = |body: &serde_json::Value| {
        body["parameter"]
            .as_array()
            .and_then(|ps| ps.iter().find(|p| p["name"] == "result"))
            .and_then(|p| p["valueBoolean"].as_bool())
    };

    for (code, expected) in [("arm", true), ("head", false)] {
        let url = format!("{}|1.0", bundles::LIMBS_VS_URL);
        let req = TestApp::params(&[
            ("url", "valueUri", &url),
            ("code", "valueCode", code),
            ("system", "valueUri", bundles::ANATOMY_CS_URL),
        ]);
        let (status, body) = app.post_fhir("/ValueSet/$validate-code", req).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(result(&body), Some(expected), "{code}: {body}");
    }

    let url = format!("{}|9.9", bundles::LIMBS_VS_URL);
    let req = TestApp::params(&[
        ("url", "valueUri", &url),
        ("code", "valueCode", "arm"),
        ("system", "valueUri", bundles::ANATOMY_CS_URL),
    ]);
    let (_, body) = app.post_fhir("/ValueSet/$validate-code", req).await;
    assert_ne!(
        result(&body),
        Some(true),
        "unknown version must not validate: {body}"
    );
}

/// A `url|version` canonical sent alongside `valueSetVersion` still resolves:
/// the pipe is stripped from `url`, and the explicit parameter wins, as in
/// `$expand`.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn vs_validate_code_versioned_canonical_with_explicit_value_set_version() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;
    let url = format!("{}|1.0", bundles::LIMBS_VS_URL);
    let validate = |vs_version: &'static str| {
        TestApp::params(&[
            ("url", "valueUri", &url),
            ("valueSetVersion", "valueString", vs_version),
            ("code", "valueCode", "arm"),
            ("system", "valueUri", bundles::ANATOMY_CS_URL),
        ])
    };

    let (status, body) = app
        .post_fhir("/ValueSet/$validate-code", validate("1.0"))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let result = body["parameter"]
        .as_array()
        .and_then(|ps| ps.iter().find(|p| p["name"] == "result"))
        .and_then(|p| p["valueBoolean"].as_bool());
    assert_eq!(result, Some(true), "{body}");

    // `valueSetVersion=9.9` overrides `|1.0`, so the lookup misses.
    let (status, body) = app
        .post_fhir("/ValueSet/$validate-code", validate("9.9"))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(
        body.to_string().contains("limbs|9.9"),
        "explicit valueSetVersion must win: {body}"
    );
}

/// Regression: when a request specifies `version=1.0.0` and the CodeSystem
/// exists at that version (even though a newer version also exists), the
/// response `version` parameter must echo the *requested* version ("1.0.0"),
/// not the latest stored version ("1.2.0").
///
/// Covers the IG `version-code-v10-vs10-response-parameters` fixture.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn vs_validate_code_version_echoes_requested_version() {
    let app = TestApp::new();

    // Import a bundle with two versions of the same CodeSystem plus a
    // ValueSet that pins version 1.0.0.
    let bundle = serde_json::json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [
            {
                "resource": {
                    "resourceType": "CodeSystem",
                    "id": "multi-version-cs-v100",
                    "url": "http://hts.test/cs/multi-version",
                    "version": "1.0.0",
                    "status": "active",
                    "content": "complete",
                    "concept": [
                        { "code": "code1", "display": "Code One v1.0.0" }
                    ]
                }
            },
            {
                "resource": {
                    "resourceType": "CodeSystem",
                    "id": "multi-version-cs-v120",
                    "url": "http://hts.test/cs/multi-version",
                    "version": "1.2.0",
                    "status": "active",
                    "content": "complete",
                    "concept": [
                        { "code": "code1", "display": "Code One v1.2.0" },
                        { "code": "code2", "display": "Code Two v1.2.0" }
                    ]
                }
            },
            {
                "resource": {
                    "resourceType": "ValueSet",
                    "id": "vs-pins-v100",
                    "url": "http://hts.test/vs/pins-v100",
                    "version": "1.0",
                    "status": "active",
                    "compose": {
                        "include": [
                            {
                                "system": "http://hts.test/cs/multi-version",
                                "version": "1.0.0"
                            }
                        ]
                    }
                }
            }
        ]
    })
    .to_string();
    app.import_bundle_ok(&bundle).await;

    // Validate code1 with explicit version=1.0.0 against the VS that pins 1.0.0.
    let req = TestApp::params(&[
        ("url", "valueUri", "http://hts.test/vs/pins-v100"),
        ("code", "valueCode", "code1"),
        ("system", "valueUri", "http://hts.test/cs/multi-version"),
        ("version", "valueString", "1.0.0"),
    ]);
    let (status, body) = app.post_fhir("/ValueSet/$validate-code", req).await;

    assert_eq!(status, StatusCode::OK, "{body}");

    let params = body["parameter"].as_array().expect("parameter array");

    let result = params
        .iter()
        .find(|p| p["name"] == "result")
        .and_then(|p| p["valueBoolean"].as_bool())
        .expect("expected result parameter");

    assert!(
        result,
        "code1 should be valid in the 1.0.0-pinned VS; body={body}"
    );

    // The version echoed back MUST be "1.0.0", not "1.2.0" (the latest stored
    // version that `code_system_version_for_url` would otherwise return).
    let version = params
        .iter()
        .find(|p| p["name"] == "version")
        .and_then(|p| p["valueString"].as_str())
        .expect("expected version parameter in response");

    assert_eq!(
        version, "1.0.0",
        "response must echo the requested version (1.0.0), not the latest (1.2.0)"
    );
}

// ── GET /ValueSet (search) ────────────────────────────────────────────────────

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn search_value_sets_no_filter_returns_bundle() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;

    let (status, body) = app.get_fhir("/ValueSet").await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["resourceType"], "Bundle");
    assert_eq!(body["type"], "searchset");
    let entries = body["entry"].as_array().expect("entry array");
    assert!(!entries.is_empty(), "should return at least one ValueSet");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn search_value_sets_by_url_returns_match() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;

    let url = format!("/ValueSet?url={}", bundles::LIMBS_VS_URL);
    let (status, body) = app.get_fhir(&url).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let entries = body["entry"].as_array().expect("entry array");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["resource"]["url"], bundles::LIMBS_VS_URL);
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn search_value_sets_unknown_url_returns_empty() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;

    let (status, body) = app
        .get_fhir("/ValueSet?url=http://hts.test/no-such-vs")
        .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let entries = body["entry"].as_array().expect("entry array");
    assert!(entries.is_empty());
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn search_value_sets_by_name() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;

    let (status, body) = app.get_fhir("/ValueSet?name=LimbsVS").await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let entries = body["entry"].as_array().expect("entry array");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["resource"]["name"], "LimbsVS");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn search_value_sets_pagination() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;

    let (status, body) = app.get_fhir("/ValueSet?_count=1").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let entries = body["entry"].as_array().expect("entry array");
    assert!(entries.len() <= 1);

    let (status2, body2) = app.get_fhir("/ValueSet?_offset=9999").await;
    assert_eq!(status2, StatusCode::OK, "{body2}");
    assert!(body2["entry"].as_array().expect("entry array").is_empty());
}

// ── Instance-level: /ValueSet/{id}/$expand ────────────────────────────────────

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn expand_by_id_post_returns_same_as_system_level() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;

    // System-level
    let req = TestApp::params(&[("url", "valueUri", bundles::LIMBS_VS_URL)]);
    let (_, system_body) = app.post_fhir("/ValueSet/$expand", req).await;

    // Instance-level (the ValueSet has id="limbs" in the r4_bundle)
    let (status, by_id_body) = app
        .post_fhir(
            "/ValueSet/limbs/$expand",
            r#"{"resourceType":"Parameters","parameter":[]}"#,
        )
        .await;

    assert_eq!(status, StatusCode::OK, "{by_id_body}");
    assert_eq!(by_id_body["resourceType"], "ValueSet");

    let system_codes: Vec<&str> = system_body["expansion"]["contains"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["code"].as_str())
        .collect();
    let by_id_codes: Vec<&str> = by_id_body["expansion"]["contains"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["code"].as_str())
        .collect();

    assert_eq!(
        system_codes.len(),
        by_id_codes.len(),
        "instance-level and system-level expand should return the same codes"
    );
    for code in &system_codes {
        assert!(
            by_id_codes.contains(code),
            "missing code {code} in by-id expand"
        );
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn expand_by_id_get_returns_expansion() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;

    let (status, body) = app.get_fhir("/ValueSet/limbs/$expand").await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["resourceType"], "ValueSet");
    let contains = body["expansion"]["contains"].as_array().expect("contains");
    assert_eq!(contains.len(), 3, "expected 3 codes");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn expand_by_id_unknown_id_returns_404() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;

    let (status, _) = app
        .post_fhir(
            "/ValueSet/no-such-id/$expand",
            r#"{"resourceType":"Parameters","parameter":[]}"#,
        )
        .await;

    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ── Instance-level: /ValueSet/{id}/$validate-code ────────────────────────────

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn vs_validate_by_id_post_included_code_returns_true() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;

    let req = TestApp::params(&[
        ("code", "valueCode", "arm"),
        ("system", "valueUri", bundles::ANATOMY_CS_URL),
    ]);
    let (status, body) = app.post_fhir("/ValueSet/limbs/$validate-code", req).await;

    assert_eq!(status, StatusCode::OK, "{body}");

    let result = body["parameter"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "result")
        .and_then(|p| p["valueBoolean"].as_bool())
        .expect("expected result param");

    assert!(result, "'arm' should be in the limbs ValueSet");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn vs_validate_by_id_unknown_id_returns_404() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;

    let req = TestApp::params(&[
        ("code", "valueCode", "arm"),
        ("system", "valueUri", bundles::ANATOMY_CS_URL),
    ]);
    let (status, _) = app
        .post_fhir("/ValueSet/no-such-id/$validate-code", req)
        .await;

    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ── too-costly expansion limit ────────────────────────────────────────────────

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn expand_exceeds_limit_returns_422_too_costly() {
    use axum::{body::Body, http::Request};
    use helios_hts::{backends::SqliteTerminologyBackend, config::HtsConfig, state::AppState};
    use tower::ServiceExt;

    // Build a minimal app with max_expansion_size = 1 (limbs VS has 3 codes).
    let backend = SqliteTerminologyBackend::in_memory().unwrap();
    let state = AppState::new(backend).with_max_expansion_size(1);
    let config = HtsConfig::default();
    let app = helios_hts::server::create_app(&config, state);

    // Import the bundle so the ValueSet exists.
    let import_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/import")
                .header("content-type", "application/fhir+json")
                .body(Body::from(bundles::r4_bundle()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(import_response.status().is_success());

    // Now expand — should be rejected as too-costly.
    let req = TestApp::params(&[("url", "valueUri", bundles::LIMBS_VS_URL)]);
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/ValueSet/$expand")
                .header("content-type", "application/fhir+json")
                .body(Body::from(req))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        response.status(),
        axum::http::StatusCode::UNPROCESSABLE_ENTITY
    );

    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let issue_code = body["issue"][0]["code"].as_str().unwrap_or("");
    assert_eq!(issue_code, "too-costly");
    // The IG `big/expand-no-limit-outcome` fixture compares this id.
    assert_eq!(
        body["issue"][0]["extension"][0]["valueString"], "VALUESET_TOO_COSTLY",
        "{body}"
    );
}

/// An app whose configured limit is `limit` and whose header ceiling is
/// `ceiling`, with `bundle` imported.
#[cfg(feature = "sqlite")]
async fn capped_app(limit: u32, ceiling: u32, bundle: &str) -> axum::Router {
    use axum::{body::Body, http::Request};
    use helios_hts::{backends::SqliteTerminologyBackend, config::HtsConfig, state::AppState};
    use tower::ServiceExt;

    let backend = SqliteTerminologyBackend::in_memory().unwrap();
    let state = AppState::new(backend)
        .with_max_expansion_size(limit)
        .with_max_expansion_size_ceiling(ceiling);
    let app = helios_hts::server::create_app(&HtsConfig::default(), state);
    let import_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/import")
                .header("content-type", "application/fhir+json")
                .body(Body::from(bundle.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(import_response.status().is_success());
    app
}

#[cfg(feature = "sqlite")]
async fn expand_status(
    app: axum::Router,
    body: serde_json::Value,
    threshold_header: Option<&str>,
) -> StatusCode {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    let mut request = Request::builder()
        .method("POST")
        .uri("/ValueSet/$expand")
        .header("content-type", "application/fhir+json");
    if let Some(threshold) = threshold_header {
        request = request.header("x-too-costly-threshold", threshold);
    }
    app.oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap()
        .status()
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn the_threshold_header_raises_the_limit_only_up_to_the_ceiling() {
    let body = serde_json::json!({
        "resourceType": "Parameters",
        "parameter": [{"name": "url", "valueUri": bundles::LIMBS_VS_URL}]
    });

    // The limbs value set has three codes: a header within the ceiling lifts the limit.
    let app = capped_app(1, 5, bundles::r4_bundle()).await;
    assert_eq!(
        expand_status(app, body.clone(), Some("5")).await,
        StatusCode::OK
    );

    // Above the ceiling the header is clamped, so three codes still exceed it.
    let app = capped_app(1, 2, bundles::r4_bundle()).await;
    assert_eq!(
        expand_status(app, body, Some("10")).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_body_parameter_cannot_raise_the_expansion_limit() {
    let body = serde_json::json!({
        "resourceType": "Parameters",
        "parameter": [
            {"name": "url", "valueUri": bundles::LIMBS_VS_URL},
            {"name": "__max_expansion_size__", "valueInteger": 10}
        ]
    });
    let app = capped_app(1, 100, bundles::r4_bundle()).await;
    assert_eq!(
        expand_status(app, body, None).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_tree_expansion_is_subject_to_the_limit() {
    let body = serde_json::json!({
        "resourceType": "Parameters",
        "parameter": [
            {"name": "url", "valueUri": bundles::ECL_ISA_VS_URL},
            {"name": "hierarchical", "valueBoolean": true}
        ]
    });
    let app = capped_app(1, 100, bundles::ecl_bundle()).await;
    assert_eq!(
        expand_status(app, body, None).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

/// `count` pages a flat expansion, but a tree ignores it and returns every
/// code, so a tree with `count` must still be held to the limit.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_tree_expansion_with_count_is_subject_to_the_limit() {
    let body = serde_json::json!({
        "resourceType": "Parameters",
        "parameter": [
            {"name": "url", "valueUri": bundles::ECL_ISA_VS_URL},
            {"name": "hierarchical", "valueBoolean": true},
            {"name": "count", "valueInteger": 1}
        ]
    });
    let app = capped_app(1, 100, bundles::ecl_bundle()).await;
    assert_eq!(
        expand_status(app, body, None).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

/// A ceiling configured below the limit must not let the header, which asks
/// for more codes, lower the limit instead.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_ceiling_below_the_limit_never_lowers_it() {
    let body = serde_json::json!({
        "resourceType": "Parameters",
        "parameter": [{"name": "url", "valueUri": bundles::LIMBS_VS_URL}]
    });
    // Limit 5 lets the three limbs codes through; a ceiling of 2 would cut
    // the header's 10 down to 2 if it were taken as is.
    let app = capped_app(5, 2, bundles::r4_bundle()).await;
    assert_eq!(expand_status(app, body, Some("10")).await, StatusCode::OK);
}

/// POST `body` to `/ValueSet/$expand`, returning the status and the response.
#[cfg(feature = "sqlite")]
async fn expand_json(
    app: axum::Router,
    body: serde_json::Value,
    threshold_header: Option<&str>,
) -> (StatusCode, serde_json::Value) {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    let mut request = Request::builder()
        .method("POST")
        .uri("/ValueSet/$expand")
        .header("content-type", "application/fhir+json");
    if let Some(threshold) = threshold_header {
        request = request.header("x-too-costly-threshold", threshold);
    }
    let response = app
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

#[cfg(feature = "sqlite")]
fn limbs_page(count: u64, offset: Option<u64>) -> serde_json::Value {
    let mut parameter = vec![
        serde_json::json!({"name": "url", "valueUri": bundles::LIMBS_VS_URL}),
        serde_json::json!({"name": "count", "valueInteger": count}),
    ];
    if let Some(offset) = offset {
        parameter.push(serde_json::json!({"name": "offset", "valueInteger": offset}));
    }
    serde_json::json!({"resourceType": "Parameters", "parameter": parameter})
}

#[cfg(feature = "sqlite")]
fn expansion_codes(response: &serde_json::Value) -> Vec<String> {
    response["expansion"]["contains"]
        .as_array()
        .map(|contains| {
            contains
                .iter()
                .filter_map(|entry| entry["code"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// A `count` larger than the limit does not switch the limit off: the page
/// is cut to the limit, and `expansion.parameter` reports the size served.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_count_above_the_limit_is_lowered_to_the_limit() {
    // The limbs value set has three codes.
    let app = capped_app(2, 100, bundles::r4_bundle()).await;
    let (status, response) = expand_json(app, limbs_page(u64::from(u32::MAX), None), None).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(expansion_codes(&response).len(), 2, "{response}");
    let echoed = response["expansion"]["parameter"]
        .as_array()
        .and_then(|parameters| parameters.iter().find(|p| p["name"] == "count"))
        .and_then(|p| p["valueInteger"].as_u64());
    assert_eq!(echoed, Some(2), "{response}");

    // A value past the 32-bit range is lowered as well, not wrapped.
    let app = capped_app(2, 100, bundles::r4_bundle()).await;
    let (status, response) =
        expand_json(app, limbs_page(u64::from(u32::MAX) + 2, None), None).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(expansion_codes(&response).len(), 2, "{response}");
}

/// The query-string form of the same request.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_count_above_the_limit_in_a_get_is_lowered_to_the_limit() {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    let app = capped_app(1, 100, bundles::r4_bundle()).await;
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/ValueSet/$expand?url={}&count=4294967295",
                    bundles::LIMBS_VS_URL
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let response: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(expansion_codes(&response).len(), 1, "{response}");
}

/// A `count` within the limit still pages through an expansion that is
/// larger than the limit.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_count_within_the_limit_pages_an_expansion_over_the_limit() {
    let mut seen = Vec::new();
    for offset in 0..3 {
        let app = capped_app(1, 100, bundles::r4_bundle()).await;
        let (status, response) = expand_json(app, limbs_page(1, Some(offset)), None).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let codes = expansion_codes(&response);
        assert_eq!(codes.len(), 1, "{response}");
        seen.extend(codes);
    }
    seen.sort();
    assert_eq!(seen, ["arm", "leg", "limb"]);
}

/// The header moves the limit a `count` is lowered to, and is itself held
/// to the ceiling.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_count_is_lowered_to_the_limit_the_threshold_header_sets() {
    let app = capped_app(1, 100, bundles::r4_bundle()).await;
    let (status, response) = expand_json(app, limbs_page(50, None), Some("2")).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(expansion_codes(&response).len(), 2, "{response}");

    let app = capped_app(1, 2, bundles::r4_bundle()).await;
    let (status, response) = expand_json(app, limbs_page(50, None), Some("10")).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(expansion_codes(&response).len(), 2, "{response}");
}

// ── negative cache vs tx-resource ─────────────────────────────────────────────

/// A url-only miss is remembered so later url-only requests skip the store;
/// a request that supplies the ValueSet inline as a `tx-resource` never
/// consults the store for that url and must not be answered by that miss.
#[tokio::test]
async fn a_url_only_miss_does_not_poison_a_tx_resource_expansion() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;
    let url = "http://hts.test/vs/not-in-store";

    let (status, _) = app.get_fhir(&format!("/ValueSet/$expand?url={url}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let body = serde_json::json!({
        "resourceType": "Parameters",
        "parameter": [
            {"name": "url", "valueUri": url},
            {"name": "tx-resource", "resource": {
                "resourceType": "ValueSet",
                "url": url,
                "status": "active",
                "compose": {"include": [{
                    "system": bundles::ANATOMY_CS_URL,
                    "concept": [{"code": "arm"}]
                }]}
            }}
        ]
    });
    let (status, expansion) = app.post_fhir("/ValueSet/$expand", body.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{expansion}");
    assert_eq!(expansion["expansion"]["contains"][0]["code"], "arm");

    let (status, _) = app.get_fhir(&format!("/ValueSet/$expand?url={url}")).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the url-only miss still stands"
    );
}

/// A miss for one version, or for a `date` the ValueSet does not reach, says
/// nothing about the url: the stored ValueSet keeps expanding for everyone.
#[tokio::test]
async fn a_version_or_date_miss_does_not_hide_the_stored_value_set() {
    let url = bundles::LIMBS_VS_URL;
    for narrowed in [
        format!("url={url}%7C9.9.9"),
        format!("url={url}&valueSetVersion=9.9.9"),
        format!("url={url}&date=1900-01-01"),
    ] {
        let app = TestApp::new();
        app.import_bundle_ok(bundles::r4_bundle()).await;

        let (status, _) = app.get_fhir(&format!("/ValueSet/$expand?{narrowed}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{narrowed}");

        let (status, body) = app.get_fhir(&format!("/ValueSet/$expand?url={url}")).await;
        assert_eq!(status, StatusCode::OK, "after {narrowed}: {body}");
        let (status, body) = app
            .get_fhir(&format!("/ValueSet/$expand?url={url}%7C1.0"))
            .await;
        assert_eq!(status, StatusCode::OK, "after {narrowed}: {body}");
    }
}

/// A miss answered from the negative cache reads the same as the miss that
/// filled it, for every way of naming the ValueSet.
#[tokio::test]
async fn a_cached_expand_miss_reads_like_a_fresh_one() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;
    let url = "http://hts.test/vs/not-in-store";

    let (_, bare) = app.get_fhir(&format!("/ValueSet/$expand?url={url}")).await;
    assert_eq!(
        bare["issue"][0]["details"]["text"],
        format!("A definition for the value Set '{url}' could not be found")
    );
    for request in [
        format!("url={url}"),
        format!("url={url}%7C2.0"),
        format!("url={url}&valueSetVersion=2.0"),
        format!("url={url}&date=2020-01-01"),
    ] {
        let (status, fresh) = app.get_fhir(&format!("/ValueSet/$expand?{request}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{request}");
        // Errors are never in the response caches, so the repeat is answered
        // by the negative cache.
        let (status, cached) = app.get_fhir(&format!("/ValueSet/$expand?{request}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{request}");
        assert_eq!(cached, fresh, "{request}");
    }
}

// ── valueCoding / valueCodeableConcept inputs ─────────────────────────────────

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn vs_validate_coding_in_set_returns_true() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;

    let body = serde_json::json!({
        "resourceType": "Parameters",
        "parameter": [
            {"name": "url", "valueUri": bundles::LIMBS_VS_URL},
            {
                "name": "coding",
                "valueCoding": {
                    "system": bundles::ANATOMY_CS_URL,
                    "code": "arm"
                }
            }
        ]
    })
    .to_string();

    let (status, body) = app.post_fhir("/ValueSet/$validate-code", body).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let result = body["parameter"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "result")
        .and_then(|p| p["valueBoolean"].as_bool())
        .expect("result param");

    assert!(
        result,
        "'arm' via valueCoding should be in the limbs ValueSet"
    );
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn vs_validate_codeable_concept_one_match_returns_true() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;

    let body = serde_json::json!({
        "resourceType": "Parameters",
        "parameter": [
            {"name": "url", "valueUri": bundles::LIMBS_VS_URL},
            {
                "name": "codeableConcept",
                "valueCodeableConcept": {
                    "coding": [
                        {"system": bundles::ANATOMY_CS_URL, "code": "head"}, // not in VS
                        {"system": bundles::ANATOMY_CS_URL, "code": "arm"}   // in VS
                    ]
                }
            }
        ]
    })
    .to_string();

    let (status, body) = app.post_fhir("/ValueSet/$validate-code", body).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let result = body["parameter"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "result")
        .and_then(|p| p["valueBoolean"].as_bool())
        .expect("result param");

    assert!(result, "at least one coding should match the ValueSet");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn vs_validate_codeable_concept_no_match_returns_false() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;

    let body = serde_json::json!({
        "resourceType": "Parameters",
        "parameter": [
            {"name": "url", "valueUri": bundles::LIMBS_VS_URL},
            {
                "name": "codeableConcept",
                "valueCodeableConcept": {
                    "coding": [
                        {"system": bundles::ANATOMY_CS_URL, "code": "head"},
                        {"system": bundles::ANATOMY_CS_URL, "code": "body"}
                    ]
                }
            }
        ]
    })
    .to_string();

    let (status, body) = app.post_fhir("/ValueSet/$validate-code", body).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let result = body["parameter"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "result")
        .and_then(|p| p["valueBoolean"].as_bool())
        .expect("result param");

    assert!(!result, "no coding should match the limbs ValueSet");
}

// ── Phase 8: XML format support ───────────────────────────────────────────────

// ── hierarchical $expand ──────────────────────────────────────────────────────

/// $expand with `hierarchical=true` returns a tree-structured expansion.
///
/// The limbs ValueSet contains `limb`, `arm`, `leg`.
/// Hierarchy: limb → arm, leg.  `body` (parent of `limb`) is not in the
/// expansion, so `limb` becomes the single root with arm + leg nested under it.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn expand_hierarchical_returns_nested_tree() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;

    let req = serde_json::json!({
        "resourceType": "Parameters",
        "parameter": [
            {"name": "url", "valueUri": bundles::LIMBS_VS_URL},
            {"name": "hierarchical", "valueBoolean": true}
        ]
    })
    .to_string();
    let (status, body) = app.post_fhir("/ValueSet/$expand", req).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["resourceType"], "ValueSet");

    // Enumerated composes (every include carries explicit concept[]) are
    // returned flat regardless of `hierarchical=true`, matching the
    // tx-ecosystem-ig parameters/parameters-expand-enum-hierarchy fixture
    // (curated lists are not retrofitted with the underlying CS hierarchy).
    assert_eq!(body["expansion"]["total"], 3);
    let contains = body["expansion"]["contains"]
        .as_array()
        .expect("expected expansion.contains array");
    assert_eq!(
        contains.len(),
        3,
        "enumerated VS should expand flat: {body}"
    );
    let codes: Vec<&str> = contains.iter().filter_map(|c| c["code"].as_str()).collect();
    assert!(codes.contains(&"limb"));
    assert!(codes.contains(&"arm"));
    assert!(codes.contains(&"leg"));
}

/// $expand with `hierarchical=false` (or absent) returns the flat list unchanged.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn expand_hierarchical_false_returns_flat_list() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;

    let req = serde_json::json!({
        "resourceType": "Parameters",
        "parameter": [
            {"name": "url", "valueUri": bundles::LIMBS_VS_URL},
            {"name": "hierarchical", "valueBoolean": false}
        ]
    })
    .to_string();
    let (status, body) = app.post_fhir("/ValueSet/$expand", req).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let contains = body["expansion"]["contains"]
        .as_array()
        .expect("expected expansion.contains array");

    // Flat: 3 codes, no nesting
    assert_eq!(contains.len(), 3);
    for c in contains {
        let nested = c["contains"].as_array();
        let is_empty = nested.is_none_or(|a| a.is_empty());
        assert!(is_empty, "flat mode should not nest children, got: {body}");
    }
}

/// $expand with `Accept: application/fhir+xml` should return valid FHIR XML.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn expand_xml_response_contains_valueset_root() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;

    let req = TestApp::params(&[("url", "valueUri", bundles::LIMBS_VS_URL)]);
    let (status, body) = app.post_fhir_xml("/ValueSet/$expand", req).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains("<ValueSet xmlns=\"http://hl7.org/fhir\">"),
        "expected FHIR XML ValueSet root, got: {body}"
    );
    assert!(body.contains("</ValueSet>"), "got: {body}");
    // The expansion contains system + code attributes.
    assert!(body.contains("system"), "got: {body}");
}

// ── Implicit ValueSet from CodeSystem.valueSet ────────────────────────────────

/// $expand with a URL that matches `CodeSystem.valueSet` (no explicit ValueSet
/// resource) returns all codes in that CodeSystem.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn expand_implicit_vs_returns_all_cs_codes() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::implicit_vs_bundle()).await;

    let req = TestApp::params(&[("url", "valueUri", bundles::IMPLICIT_VS_URL)]);
    let (status, body) = app.post_fhir("/ValueSet/$expand", req).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["resourceType"], "ValueSet");

    let contains = body["expansion"]["contains"]
        .as_array()
        .expect("expected expansion.contains");

    assert_eq!(contains.len(), 3, "expected 3 codes (bone, muscle, nerve)");

    let codes: Vec<&str> = contains.iter().filter_map(|c| c["code"].as_str()).collect();
    assert!(codes.contains(&"bone"), "expected 'bone'");
    assert!(codes.contains(&"muscle"), "expected 'muscle'");
    assert!(codes.contains(&"nerve"), "expected 'nerve'");
}

/// The `total` in the expansion equals the number of codes in the CodeSystem.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn expand_implicit_vs_total_matches_concept_count() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::implicit_vs_bundle()).await;

    let req = TestApp::params(&[("url", "valueUri", bundles::IMPLICIT_VS_URL)]);
    let (status, body) = app.post_fhir("/ValueSet/$expand", req).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["expansion"]["total"], 3);
}

// ── $expand: implicit ValueSets over the expansion limit ─────────────────────

#[cfg(feature = "sqlite")]
async fn get_json(app: axum::Router, uri: &str) -> (StatusCode, serde_json::Value) {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    let response = app
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

/// The anatomy code system has more concepts than the limit of one. Whether
/// such a set is answered depends only on the request, never on whether an
/// earlier request left it in the server's derived cache: none of these
/// requests may persist it, and each is answered the same on every repeat.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn an_implicit_value_set_over_the_limit_is_answered_per_request_shape() {
    let app = capped_app(1, 1, bundles::r4_bundle()).await;
    let base = "/ValueSet/$expand?url=http%3A%2F%2Fhts.test%2Fanatomy%3Ffhir_vs";

    for round in 0..2 {
        // A count of zero asks for the total alone.
        let (status, body) = get_json(app.clone(), &format!("{base}&count=0")).await;
        assert_eq!(status, StatusCode::OK, "round {round}: {body}");
        let total = body["expansion"]["total"].as_u64().unwrap_or(0);
        assert!(total > 1, "round {round}: {body}");
        assert!(
            body["expansion"]["contains"]
                .as_array()
                .is_none_or(Vec::is_empty)
        );

        // No page size and no filter: over the limit.
        let (status, body) = get_json(app.clone(), base).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "round {round}");
        assert_eq!(body["issue"][0]["code"], "too-costly", "round {round}");

        // The limit applies to what a filter leaves.
        let (status, body) = get_json(app.clone(), &format!("{base}&filter=arm")).await;
        assert_eq!(status, StatusCode::OK, "round {round}: {body}");
        let contains = body["expansion"]["contains"].as_array().unwrap();
        assert_eq!(contains.len(), 1, "round {round}: {body}");
        assert_eq!(contains[0]["code"], "arm");

        // A page of a large set is always served.
        let (status, body) = get_json(app.clone(), &format!("{base}&count=1&offset=1")).await;
        assert_eq!(status, StatusCode::OK, "round {round}: {body}");
        assert_eq!(body["expansion"]["contains"].as_array().unwrap().len(), 1);
    }
}

/// `$validate-code` against a `CodeSystem.valueSet` link answers from the
/// code system itself.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn validate_code_against_a_code_system_value_set_link() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::implicit_vs_bundle()).await;

    for (code, expected) in [("bone", true), ("femur", false)] {
        let req = TestApp::params(&[
            ("url", "valueUri", bundles::IMPLICIT_VS_URL),
            ("system", "valueUri", "http://hts.test/anatomy-implicit"),
            ("code", "valueCode", code),
        ]);
        let (status, body) = app.post_fhir("/ValueSet/$validate-code", req).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let result = body["parameter"]
            .as_array()
            .and_then(|p| p.iter().find(|p| p["name"] == "result"))
            .and_then(|p| p["valueBoolean"].as_bool());
        assert_eq!(result, Some(expected), "{code}: {body}");
    }
}

/// `$validate-code` against an inline ValueSet that pins a version nobody
/// loaded names the versions there are, without the marker the backends put in
/// front of that text for `$expand`.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn validate_code_of_an_unknown_pinned_version_shows_no_internal_marker() {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::ecl_bundle()).await;
    let body = serde_json::json!({"resourceType": "Parameters", "parameter": [
        {"name": "valueSet", "resource": {
            "resourceType": "ValueSet",
            "url": "http://hts.test/vs/pinned",
            "status": "active",
            "compose": {"include": [{"system": "http://hts.test/anatomy", "version": "9.9"}]}
        }},
        {"name": "system", "valueUri": "http://hts.test/anatomy"},
        {"name": "code", "valueCode": "arm"}
    ]});
    let (status, answer) = app
        .post_fhir("/ValueSet/$validate-code", body.to_string())
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
    let answer = answer.to_string();
    assert!(answer.contains("Valid versions: 1.0"), "{answer}");
    assert!(!answer.contains("__"), "{answer}");
}

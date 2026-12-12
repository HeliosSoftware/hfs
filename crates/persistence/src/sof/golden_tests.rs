//! Full SQL and binding snapshots of the private SQL runner preamble.
//!
//! Normal tests only compare. Regenerate deliberately with
//! `HFS_UPDATE_SOF_GOLDEN=1 cargo test -p helios-persistence --lib --features postgres sof::golden_tests`.

use helios_fhir::FhirVersion;
use serde_json::{Value, json};

use crate::core::sof_runner::{ViewFilters, ViewSlice};

use super::compiler::SqlDialect;
use super::ir::LitValue;
use super::runtime::{RuntimeParam, prepare_sql_export_page, prepare_sql_run};

struct Case {
    name: &'static str,
    view: Value,
    filters: ViewFilters,
    /// Prepared as one keyset page of an id-ordered export read.
    paged: bool,
}

fn view(resource: &str, select: Value) -> Value {
    json!({"resourceType":"ViewDefinition","resource":resource,"status":"active","select":select})
}

fn cases() -> Vec<Case> {
    let patient = |name, select| Case {
        name,
        view: view("Patient", select),
        filters: ViewFilters::default(),
        paged: false,
    };
    let mut cases = vec![
        patient(
            "flat",
            json!([{"column":[{"path":"id","name":"id"},{"path":"active","name":"active","type":"boolean"}]}]),
        ),
        patient(
            "foreach",
            json!([{"column":[{"path":"id","name":"r"}]},{"forEach":"name","column":[{"path":"family","name":"u0"}]}]),
        ),
        patient(
            "nullable",
            json!([{"forEachOrNull":"name.where(use = 'official')","column":[{"path":"family","name":"family"}]}]),
        ),
        patient(
            "nested",
            json!([{"forEach":"name","select":[{"column":[{"path":"family","name":"family"}]},
            {"forEach":"given","column":[{"path":"$this","name":"given","type":"string"}]}]}]),
        ),
        patient(
            "chained",
            json!([{"forEach":"name.given","column":[{"path":"$this","name":"given","type":"string"}]}]),
        ),
        patient(
            "cartesian",
            json!([{"forEach":"name","column":[{"path":"family","name":"family"}]},
            {"forEach":"address","column":[{"path":"city","name":"city"}]}]),
        ),
        patient(
            "union",
            json!([{"unionAll":[{"column":[{"path":"id","name":"value"}]},
            {"forEach":"name","column":[{"path":"family","name":"value"}]}]}]),
        ),
        patient(
            "indexed",
            json!([{"forEachOrNull":"name[1]","column":[{"path":"family","name":"family"}]}]),
        ),
        patient(
            "collection",
            json!([{"column":[{"path":"name","name":"objects","collection":true},
            {"path":"name.family","name":"families","collection":true},{"path":"name.given","name":"givens","collection":true}]}]),
        ),
        patient(
            "join",
            json!([{"column":[{"path":"name.given.join('|')","name":"joined","type":"string"}]}]),
        ),
        patient(
            "pick",
            json!([{"column":[{"path":"name.where(use = 'official').first().family","name":"pick","type":"string"}]}]),
        ),
        patient(
            "bare-pick",
            json!([{"column":[{"path":"name.where(use = 'official').family","name":"pick","type":"string"}]}]),
        ),
        patient(
            "row-index-legacy",
            json!([{"forEach":"name","column":[{"path":"family","name":"family"},
            {"path":"%rowIndex","name":"index","type":"integer"}]}]),
        ),
    ];
    cases.push(Case {name:"repeat",view:view("QuestionnaireResponse",json!([
        {"column":[{"path":"id","name":"id"},{"path":"item.linkId","name":"roots","collection":true}]},
        {"repeat":["item","answer.item"],"column":[{"path":"linkId","name":"link"},
            {"path":"answer.valueString","name":"answers","collection":true},
            {"path":"answer.valueString.join('|')","name":"joined","type":"string"},
            {"path":"answer.where(valueString != 'skip').first().valueString","name":"picked","type":"string"}]}])),filters:ViewFilters::default(),paged:false});
    let flat = cases[0].view.clone();
    for (name, filters) in [
        (
            "since",
            ViewFilters {
                since: Some("2024-01-01T12:34:56.123456789Z".parse().unwrap()),
                ..Default::default()
            },
        ),
        (
            "patient",
            ViewFilters {
                patient: vec!["Patient/p2".into(), "p1".into()],
                ..Default::default()
            },
        ),
        (
            "group",
            ViewFilters {
                group: vec!["Group/g1".into(), "g2".into()],
                patient: vec!["Patient/explicit".into()],
                ..Default::default()
            },
        ),
        (
            "limit-zero",
            ViewFilters {
                limit: Some(0),
                ..Default::default()
            },
        ),
        (
            "limit-fifty",
            ViewFilters {
                limit: Some(50),
                ..Default::default()
            },
        ),
        (
            "limit-oversized",
            ViewFilters {
                limit: Some(usize::MAX),
                ..Default::default()
            },
        ),
    ] {
        cases.push(Case {
            name,
            view: flat.clone(),
            filters,
            paged: false,
        });
    }
    let mut constants = patient(
        "constant-bindings",
        json!([{"column":[
        {"path":"%text","name":"text","type":"string"},{"path":"%integer","name":"integer","type":"integer"},
        {"path":"%decimal","name":"decimal","type":"decimal"},{"path":"%boolean","name":"boolean","type":"boolean"},
        {"path":"'resources r'","name":"literal"}]}]),
    );
    constants.view["constant"] = json!([{"name":"unused","valueString":"unused"},{"name":"text","valueString":"0123"},
        {"name":"integer","valueInteger":42},{"name":"decimal","valueDecimal":1.25},{"name":"boolean","valueBoolean":true}]);
    constants.filters = ViewFilters {
        since: Some("2024-01-01T00:00:00Z".parse().unwrap()),
        patient: vec!["Patient/p1".into()],
        limit: Some(50),
        ..Default::default()
    };
    cases.push(constants);
    let mut union = cases
        .iter()
        .find(|c| c.name == "union")
        .unwrap()
        .view
        .clone();
    union["constant"] = json!([{"name":"unused","valueString":"unused"},{"name":"second","valueString":"B"},{"name":"first","valueString":"A"}]);
    union["select"] = json!([{"unionAll":[{"column":[{"path":"%first","name":"value"}]},{"column":[{"path":"%second","name":"value"}]}]}]);
    cases.push(Case {
        name: "union-runtime-filters",
        view: union,
        filters: ViewFilters {
            since: Some("2024-01-01T00:00:00Z".parse().unwrap()),
            group: vec!["g1".into()],
            patient: vec!["Patient/explicit".into()],
            limit: Some(50),
            fhir_version: None,
            local_base_url: None,
            resolve_grant: None,
            slice: None,
        },
        paged: false,
    });
    let repeat = cases
        .iter()
        .find(|c| c.name == "repeat")
        .unwrap()
        .view
        .clone();
    cases.push(Case {
        name: "repeat-runtime-filters",
        view: repeat,
        filters: ViewFilters {
            since: Some("2024-01-01T00:00:00Z".parse().unwrap()),
            patient: vec!["Patient/p1".into()],
            limit: Some(50),
            ..Default::default()
        },
        paged: false,
    });
    let questionnaire = |name, select| Case {
        name,
        view: view("Questionnaire", select),
        filters: ViewFilters::default(),
        paged: false,
    };
    cases.push(questionnaire(
        "repeat-in-foreach",
        json!([{"column":[{"path":"id","name":"id"}]},
        {"forEach":"item","select":[{"column":[{"path":"linkId","name":"top"}]},
            {"repeat":["item"],"column":[{"path":"linkId","name":"child"}]}]}]),
    ));
    cases.push(questionnaire(
        "repeat-nested",
        json!([{"repeat":["item"],"select":[{"column":[{"path":"linkId","name":"parent"}]},
            {"repeat":["item"],"column":[{"path":"linkId","name":"child"}]}]}]),
    ));
    cases.push(questionnaire(
        "repeat-siblings",
        json!([{"repeat":["item"],"column":[{"path":"linkId","name":"a"}]},
        {"repeat":["item"],"column":[{"path":"linkId","name":"b"}]}]),
    ));
    // `ObservationComponent` has no `component`: lowered as a `forEach`.
    cases.push(Case {
        name: "repeat-single-level",
        view: view(
            "Observation",
            json!([{"column":[{"path":"getResourceKey()","name":"observation_id","type":"id"}]},
            {"repeat":["component"],"column":[{"path":"code.text","name":"component_name","type":"string"},
                {"path":"code.coding.first().code","name":"component_code","type":"string"}]}]),
        ),
        filters: ViewFilters::default(),
        paged: false,
    });
    cases.push(Case {
        name: "reference-key",
        view: view(
            "Observation",
            json!([{"column":[{"path":"id","name":"id"},
            {"path":"subject.getReferenceKey()","name":"any_key","type":"string"},
            {"path":"subject.getReferenceKey(Patient)","name":"patient_key","type":"string"}]}]),
        ),
        filters: ViewFilters::default(),
        paged: false,
    });
    cases.push(patient(
        "union-in-foreach",
        json!([{"column":[{"path":"id","name":"id"}]},
        {"forEach":"contact","select":[{"unionAll":[
            {"forEach":"telecom","column":[{"path":"value","name":"value"}]},
            {"column":[{"path":"name.family","name":"value"}]}]}]}]),
    ));
    cases.push(Case {
        name: "outside-compartment",
        view: view("Library", json!([{"column":[{"path":"id","name":"id"}]}])),
        filters: ViewFilters {
            patient: vec!["Patient/p1".into()],
            ..Default::default()
        },
        paged: false,
    });
    cases.push(patient(
        "foreach-cells",
        json!([{"forEach":"contact","column":[
        {"path":"telecom","name":"objects","collection":true},
        {"path":"telecom.value","name":"values","collection":true},
        {"path":"telecom.value.join('|')","name":"joined","type":"string"},
        {"path":"telecom.where(system = 'phone').first().value","name":"pick","type":"string"}]}]),
    ));
    let mut anchors = patient(
        "literal-anchors",
        json!([{"column":[
        {"path":"'resources r'","name":"resource_literal"},
        {"path":"'r.tenant_id = ?1\n  AND r.resource_type = ?2\n  AND r.is_deleted = 0'","name":"sqlite_anchor"},
        {"path":"'r.tenant_id = $1\n  AND r.resource_type = $2\n  AND r.is_deleted = false'","name":"pg_anchor"}]}]),
    );
    anchors.filters = ViewFilters {
        since: Some("2024-01-01T00:00:00Z".parse().unwrap()),
        patient: vec!["Patient/p1".into()],
        ..Default::default()
    };
    cases.push(anchors);
    let mut exists_multi_step = patient(
        "exists-multi-step",
        json!([{"column":[{"path":"id","name":"id"}]}]),
    );
    exists_multi_step.view["where"] =
        json!([{"path":"contact.telecom.exists(system = 'phone' and value = '555')"}]);
    cases.push(exists_multi_step);
    // Keyset pages of an export read: range slots come last, no SQL LIMIT.
    for (name, source) in [
        ("export-page-flat", "flat"),
        ("export-page-foreach", "foreach"),
    ] {
        let view = cases
            .iter()
            .find(|c| c.name == source)
            .unwrap()
            .view
            .clone();
        cases.push(Case {
            name,
            view,
            filters: ViewFilters {
                since: Some("2024-01-01T00:00:00Z".parse().unwrap()),
                limit: Some(50),
                ..Default::default()
            },
            paged: true,
        });
    }
    // Peek slice pages: real cursor values bound in the trailing range slots,
    // explicit total order for unionAll/repeat, SQL LIMIT kept per dialect.
    for (name, source) in [
        ("peek-page-flat", "flat"),
        ("peek-page-foreach", "foreach"),
        ("peek-page-union", "union"),
        ("peek-page-repeat", "repeat"),
    ] {
        let view = cases
            .iter()
            .find(|c| c.name == source)
            .unwrap()
            .view
            .clone();
        cases.push(Case {
            name,
            view,
            filters: ViewFilters {
                since: Some("2024-01-01T00:00:00Z".parse().unwrap()),
                limit: Some(50),
                slice: Some(ViewSlice::Range {
                    after: "p-010".to_string(),
                    through: "p-050".to_string(),
                }),
                ..Default::default()
            },
            paged: false,
        });
    }
    // Cohort ID slice pages: explicit resource IDs bound in a separate trailing
    // TextList slot (distinct from compartment), dropping `last_updated` order
    // while keeping RuntimeOnly explicit total order for unionAll/repeat.
    for (name, source) in [
        ("peek-ids-flat", "flat"),
        ("peek-ids-foreach", "foreach"),
        ("peek-ids-union", "union"),
    ] {
        let view = cases
            .iter()
            .find(|c| c.name == source)
            .unwrap()
            .view
            .clone();
        cases.push(Case {
            name,
            view,
            filters: ViewFilters {
                since: Some("2024-01-01T00:00:00Z".parse().unwrap()),
                limit: Some(50),
                slice: Some(ViewSlice::Ids(std::sync::Arc::from([
                    "p-010".to_string(),
                    "p-025".to_string(),
                ]))),
                ..Default::default()
            },
            paged: false,
        });
    }
    cases
}

fn binding(param: &RuntimeParam) -> Value {
    match param {
        RuntimeParam::Text(value) => json!({"type":"text","value":value}),
        RuntimeParam::TextList(value) => json!({"type":"text-list","value":value}),
        RuntimeParam::Timestamp(value) => json!({"type":"timestamp","value":value.to_rfc3339()}),
        RuntimeParam::Literal(literal) => match literal {
            LitValue::Null => json!({"type":"null","value":null}),
            LitValue::Bool(value) => json!({"type":"boolean","value":value}),
            LitValue::Int(value) => json!({"type":"integer","value":value}),
            LitValue::Decimal(value) => json!({"type":"decimal","value":value}),
            LitValue::Str(value) => json!({"type":"string","value":value}),
        },
    }
}

async fn check(dialect: SqlDialect, name: &str) {
    let directory = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/sof");
    let update = std::env::var("HFS_UPDATE_SOF_GOLDEN").is_ok_and(|value| value == "1");
    if update {
        std::fs::create_dir_all(&directory).unwrap();
    }
    let cases = cases();
    assert_eq!(cases.len(), 42, "all golden cases must execute");
    for case in cases {
        let groups = || {
            vec![
                json!({"resourceType":"Group","id":"g1","member":[
                {"entity":{"reference":"Patient/p2"}},{"entity":{"reference":"Practitioner/ignored"}},
                {"entity":{"reference":"Patient/p1"}}]}),
                json!({"resourceType":"Group","id":"g2","member":[
                    {"entity":{"reference":"Patient/p2"}}]}),
            ]
        };
        let prepared = if case.paged {
            prepare_sql_export_page(
                &case.view,
                dialect,
                FhirVersion::R4,
                "golden-tenant",
                case.filters,
                |_| async { Ok(groups()) },
            )
            .await
        } else {
            prepare_sql_run(
                &case.view,
                dialect,
                FhirVersion::R4,
                "golden-tenant",
                case.filters,
                |_| async { Ok(groups()) },
            )
            .await
        }
        .expect("prepare golden run")
        .expect("nonempty golden run");
        let metadata = json!({"bindings":prepared.params.iter().map(binding).collect::<Vec<_>>(),
            "columns":prepared.query.columns,"decodes":prepared.query.column_decodes.iter().map(|decode| format!("{decode:?}")).collect::<Vec<_>>(),
            "client_limit":prepared.client_limit});
        let actual = format!(
            "{}\n\n/* Runner bindings and output metadata:\n{}\n*/\n",
            prepared.query.sql,
            serde_json::to_string_pretty(&metadata).unwrap()
        );
        let path = directory.join(format!("{}.{name}.sql", case.name));
        if update {
            std::fs::write(&path, &actual).unwrap();
        }
        let expected = std::fs::read_to_string(&path).unwrap_or_else(|error| {
            panic!(
                "{}: {error}; regenerate with HFS_UPDATE_SOF_GOLDEN=1",
                path.display()
            )
        });
        assert_eq!(
            actual,
            expected,
            "complete SQL/bindings golden {}",
            path.display()
        );
    }
}

#[tokio::test]
async fn sqlite_complete_sql_and_bindings() {
    check(SqlDialect::Sqlite, "sqlite").await;
}

#[tokio::test]
async fn postgres_complete_sql_and_bindings() {
    check(SqlDialect::Postgres, "postgres").await;
}

/// Every SQLite JSON function or operator must read the root document through
/// the TEXT cast (`CAST(r.data AS TEXT)`), never the bare `r.data` BLOB, so
/// SQLite parses the document once per row instead of once per call.
#[cfg(feature = "sqlite")]
#[test]
fn sqlite_goldens_never_pass_bare_root_to_json() {
    let bare =
        regex::Regex::new(r"json_(extract|each|type)\(\s*r\.data\b|\(?r\.data\s*->").unwrap();
    assert!(bare.is_match("json_extract(r.data, '$.id')"));
    assert!(bare.is_match("json_each( r.data, '$.name')"));
    assert!(bare.is_match("json_type(r.data, '$.name')"));
    assert!(bare.is_match("(r.data ->> '$.id')"));
    assert!(!bare.is_match("json_extract(CAST(r.data AS TEXT), '$.id')"));

    let directory = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/sof");
    let mut checked = 0;
    for entry in std::fs::read_dir(&directory).unwrap() {
        let path = entry.unwrap().path();
        if !path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".sqlite.sql"))
        {
            continue;
        }
        let sql = std::fs::read_to_string(&path).unwrap();
        if let Some(found) = bare.find(&sql) {
            panic!(
                "{} passes a bare r.data to JSON: {}",
                path.display(),
                found.as_str()
            );
        }
        checked += 1;
    }
    assert!(
        checked > 0,
        "no sqlite goldens found in {}",
        directory.display()
    );
}

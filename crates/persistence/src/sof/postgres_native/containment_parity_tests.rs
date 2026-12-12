//! Parity between the two PostgreSQL forms of `<focus>.where(<crit>).exists()`:
//! the `@>` containment test and the `EXISTS` subquery it replaces.
//!
//! The `EXISTS` form is lenient about stored JSON: a field the FHIR schema
//! declares as an array may hold a single object, a declared single value may
//! hold an array, and a code may be stored as a JSON number. The containment
//! form must return the same rows on all of it. These tests run both forms of
//! the same ViewDefinitions over generated documents of every such shape and
//! compare the results, on the oldest and the newest supported PostgreSQL.

use helios_fhir::FhirVersion;
use serde_json::{Value, json};
use testcontainers::ImageExt;
use testcontainers::runners::AsyncRunner;
use testcontainers_modules::postgres::Postgres;
use tokio_postgres::NoTls;

use super::super::compile_path::with_exists_form_only;
use super::super::compiler::{SqlDialect, compile_view_definition_dialect};

async fn start_pg(
    tag: &str,
) -> (
    testcontainers::ContainerAsync<Postgres>,
    tokio_postgres::Client,
) {
    let run_id = std::env::var("GITHUB_RUN_ID").unwrap_or_default();
    let container = crate::container_cleanup::with_cleanup_label(
        Postgres::default()
            .with_tag(tag)
            .with_label("github.run_id", &run_id),
    )
    .start()
    .await
    .unwrap_or_else(|e| panic!("start PostgreSQL {tag}: {e}"));
    let host = container.get_host().await.expect("host").to_string();
    let port = container.get_host_port_ipv4(5432).await.expect("port");
    let (client, connection) = tokio_postgres::connect(
        &format!("host={host} port={port} dbname=postgres user=postgres password=postgres"),
        NoTls,
    )
    .await
    .expect("connect to PostgreSQL");
    tokio::spawn(connection);
    (container, client)
}

/// Deterministic generator (xorshift64*), so a failure reproduces.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        (self.next() >> 33) % n
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len() as u64) as usize]
    }
}

/// JSON text of the values a `code` may hold: the strings the views look
/// for, the numbers and booleans whose text equals one of them, numbers that
/// are equal by value but print differently, and other JSON types.
const CODE_VALUES: &[&str] = &[
    r#""8462-4""#,
    r#""8462-4""#,
    r#""8462""#,
    "8462",
    "8462.0",
    "84620e-1",
    r#""true""#,
    "true",
    "false",
    r#""1.50""#,
    "1.50",
    "1.5",
    r#""0""#,
    "0",
    "0.0",
    "-0",
    r#""-1""#,
    "-1",
    "null",
    r#""other""#,
    r#"{"value":"8462-4"}"#,
    r#"["8462-4"]"#,
    r#"["8462"]"#,
    "[8462]",
];

const SYSTEM_VALUES: &[&str] = &[
    r#""http://loinc.org""#,
    r#""http://loinc.org""#,
    r#""http://loinc.org""#,
    r#""other""#,
    "1",
    "null",
    r#"["http://loinc.org"]"#,
];

/// A Coding-like object, or now and then something that is not an object.
fn coding(rng: &mut Rng) -> String {
    match rng.below(20) {
        0 => r#""8462-4""#.to_string(),
        1 => "8462".to_string(),
        2 => "null".to_string(),
        // An array where an element is expected: the `EXISTS` form does not
        // flatten it.
        3 => format!("[{}]", coding_object(rng)),
        _ => coding_object(rng),
    }
}

fn coding_object(rng: &mut Rng) -> String {
    let mut fields = Vec::new();
    if rng.below(10) < 7 {
        fields.push(format!(r#""system":{}"#, rng.pick(SYSTEM_VALUES)));
    }
    if rng.below(10) < 9 {
        fields.push(format!(r#""code":{}"#, rng.pick(CODE_VALUES)));
    }
    if rng.below(4) == 0 {
        fields.push(r#""display":"x""#.to_string());
    }
    format!("{{{}}}", fields.join(","))
}

/// The value of one field: an array of elements, a single element, or absent
/// (`None`), whatever the schema declares for it.
fn field_value(rng: &mut Rng, element: fn(&mut Rng) -> String) -> Option<String> {
    match rng.below(20) {
        0 => None,
        1..=7 => Some(element(rng)),
        8 => Some("[]".to_string()),
        _ => {
            let n = 1 + rng.below(3);
            let items: Vec<String> = (0..n).map(|_| element(rng)).collect();
            Some(format!("[{}]", items.join(",")))
        }
    }
}

fn object(fields: &[(&str, Option<String>)]) -> String {
    let fields: Vec<String> = fields
        .iter()
        .filter_map(|(name, value)| value.as_ref().map(|v| format!(r#""{name}":{v}"#)))
        .collect();
    format!("{{{}}}", fields.join(","))
}

/// A CodeableConcept-like value.
fn concept(rng: &mut Rng) -> String {
    match rng.below(20) {
        0 => r#""8462-4""#.to_string(),
        1 => "null".to_string(),
        _ => {
            let text = (rng.below(3) == 0).then(|| r#""t""#.to_string());
            object(&[("coding", field_value(rng, coding)), ("text", text)])
        }
    }
}

/// An `Observation.component`-like value.
fn component(rng: &mut Rng) -> String {
    match rng.below(20) {
        0 => "7".to_string(),
        _ => object(&[("code", field_value(rng, concept))]),
    }
}

fn observation(id: &str, rng: &mut Rng) -> String {
    object(&[
        ("resourceType", Some(r#""Observation""#.to_string())),
        ("id", Some(format!(r#""{id}""#))),
        ("code", field_value(rng, concept)),
        ("category", field_value(rng, concept)),
        ("component", field_value(rng, component)),
    ])
}

/// Number-like literals around the bound past which the containment form is
/// not used, and past what PostgreSQL's `numeric` holds: the last digit count
/// that still gets a number guard, the first that does not, a fraction of
/// 16,384 digits and an integer of 131,073.
fn long_number_literals() -> [(&'static str, String); 4] {
    [
        ("digits-1000", "7".repeat(1_000)),
        ("digits-1001", "7".repeat(1_001)),
        ("fraction-16384", format!("0.{}", "0".repeat(16_384))),
        ("integer-131073", "7".repeat(131_073)),
    ]
}

/// Documents with a fixed id, for the shapes the tests name.
fn named_documents() -> Vec<String> {
    let doc =
        |id: &str, rest: &str| format!(r#"{{"resourceType":"Observation","id":"{id}",{rest}}}"#);
    let mut long = Vec::new();
    for (name, literal) in long_number_literals() {
        long.push(doc(
            &format!("{name}-as-a-string"),
            &format!(r#""code":{{"coding":[{{"code":"{literal}"}}]}}"#),
        ));
        // The two longest cannot be stored as a number at all.
        if literal.len() <= 1_001 {
            long.push(doc(
                &format!("{name}-as-a-number"),
                &format!(r#""code":{{"coding":[{{"code":{literal}}}]}}"#),
            ));
        }
    }
    let mut docs = vec![
        // What the FHIR schema declares.
        doc(
            "conformant",
            r#""code":{"coding":[{"system":"http://loinc.org","code":"8462-4"}]}"#,
        ),
        // A single object where an array is declared.
        doc(
            "coding-is-an-object",
            r#""code":{"coding":{"system":"http://loinc.org","code":"8462-4"}}"#,
        ),
        // An array where a single value is declared.
        doc(
            "code-is-an-array",
            r#""code":[{"coding":[{"system":"http://loinc.org","code":"8462-4"}]}]"#,
        ),
        // A code stored as a JSON number.
        doc(
            "code-is-a-number",
            r#""code":{"coding":[{"system":"http://loinc.org","code":8462}]}"#,
        ),
        // Equal by value, but its text is `8462.0`.
        doc(
            "code-is-a-number-with-another-text",
            r#""code":{"coding":[{"system":"http://loinc.org","code":8462.0}]}"#,
        ),
        // A nested array is not flattened.
        doc(
            "coding-is-an-array-of-arrays",
            r#""code":{"coding":[[{"system":"http://loinc.org","code":"8462-4"}]]}"#,
        ),
        // System and code on two different codings.
        doc(
            "split-over-two-codings",
            r#""code":{"coding":[{"system":"http://loinc.org"},{"code":"8462-4"}]}"#,
        ),
    ];
    docs.extend(long);
    docs
}

async fn seed(client: &tokio_postgres::Client) -> usize {
    client
        .batch_execute(
            "CREATE TABLE resources (
                 tenant_id TEXT NOT NULL,
                 resource_type TEXT NOT NULL,
                 id TEXT NOT NULL,
                 version_id TEXT NOT NULL,
                 data JSONB NOT NULL,
                 last_updated TIMESTAMPTZ NOT NULL DEFAULT now(),
                 is_deleted BOOLEAN NOT NULL DEFAULT FALSE,
                 fhir_version TEXT NOT NULL DEFAULT '4.0',
                 PRIMARY KEY (tenant_id, resource_type, id)
             );",
        )
        .await
        .expect("create the resources table");
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut docs = named_documents();
    for i in 0..4000 {
        docs.push(observation(&format!("gen-{i:04}"), &mut rng));
    }
    let payload = format!("[{}]", docs.join(","));
    client
        .execute(
            "INSERT INTO resources (tenant_id, resource_type, id, version_id, data)
             SELECT 't', 'Observation', e->>'id', '1', e
             FROM jsonb_array_elements(($1::text)::jsonb) AS e",
            &[&payload],
        )
        .await
        .expect("insert the documents");
    docs.len()
}

fn where_view(path: &str) -> Value {
    json!({
        "resourceType": "ViewDefinition",
        "resource": "Observation",
        "status": "active",
        "where": [{"path": path}],
        "select": [{"column": [{"name": "id", "path": "id", "type": "id"}]}]
    })
}

/// The criterion as a column of each `component`, so its focus is rooted on
/// an unnested element instead of the resource.
fn component_column_view(path: &str) -> Value {
    json!({
        "resourceType": "ViewDefinition",
        "resource": "Observation",
        "status": "active",
        "select": [
            {"column": [{"name": "id", "path": "id", "type": "id"}]},
            {"forEach": "component", "column": [
                {"name": "hit", "path": path, "type": "boolean"}
            ]}
        ]
    })
}

/// Every row of `sql`, as JSON text, sorted.
async fn rows(client: &tokio_postgres::Client, sql: &str) -> Vec<String> {
    let wrapped = format!("SELECT to_jsonb(q)::text FROM ({sql}) AS q");
    let mut out: Vec<String> = client
        .query(&wrapped, &[&"t", &"Observation"])
        .await
        .unwrap_or_else(|e| panic!("run {sql}: {e}"))
        .iter()
        .map(|row| row.get(0))
        .collect();
    out.sort();
    out
}

/// Compiles `view` in both forms, checks that they are the two forms, runs
/// them, and returns the rows after asserting that they are the same.
async fn same_rows_in_both_forms(
    client: &tokio_postgres::Client,
    tag: &str,
    view: &Value,
) -> Vec<String> {
    let compile = || {
        compile_view_definition_dialect(view, SqlDialect::Postgres, FhirVersion::default_enabled())
            .expect("compile the view")
            .sql
    };
    let containment = compile();
    let exists = with_exists_form_only(compile);
    assert!(
        containment.contains("@>"),
        "expected the containment form:\n{containment}"
    );
    assert!(
        !exists.contains("@>") && exists.contains("EXISTS (SELECT 1"),
        "expected the EXISTS form:\n{exists}"
    );
    let got = rows(client, &containment).await;
    let want = rows(client, &exists).await;
    if got != want {
        let extra: Vec<&String> = got.iter().filter(|r| !want.contains(r)).take(5).collect();
        let missing: Vec<&String> = want.iter().filter(|r| !got.contains(r)).take(5).collect();
        panic!(
            "PG {tag}: the containment form returns {} rows and the EXISTS form {}\n\
             only in the containment form: {extra:?}\nonly in the EXISTS form: {missing:?}\n\
             view: {view}\ncontainment SQL:\n{containment}",
            got.len(),
            want.len()
        );
    }
    got
}

fn has_id(rows: &[String], id: &str) -> bool {
    rows.iter().any(|row| row.contains(&format!(r#""{id}""#)))
}

async fn assert_containment_matches_exists(tag: &str) {
    let (_container, client) = start_pg(tag).await;
    let total = seed(&client).await;

    // The shapes named in the tests above, one by one.
    let loinc = same_rows_in_both_forms(
        &client,
        tag,
        &where_view("code.coding.where(system = 'http://loinc.org' and code = '8462-4').exists()"),
    )
    .await;
    for id in ["conformant", "coding-is-an-object", "code-is-an-array"] {
        assert!(has_id(&loinc, id), "PG {tag}: {id} must match");
    }
    for id in ["coding-is-an-array-of-arrays", "split-over-two-codings"] {
        assert!(!has_id(&loinc, id), "PG {tag}: {id} must not match");
    }
    let numeric = same_rows_in_both_forms(
        &client,
        tag,
        &where_view("code.coding.where(system = 'http://loinc.org' and code = '8462').exists()"),
    )
    .await;
    assert!(
        has_id(&numeric, "code-is-a-number"),
        "PG {tag}: a code stored as the number 8462 matches code = '8462'"
    );
    assert!(
        !has_id(&numeric, "code-is-a-number-with-another-text"),
        "PG {tag}: 8462.0 prints as '8462.0' and does not match code = '8462'"
    );

    // Every criterion shape the containment form covers, over all documents.
    let criteria = [
        "code.coding.where(code = '8462-4').exists()",
        "code.coding.where(system = 'http://loinc.org' and code = '8462-4').empty()",
        "code.coding.where(code = '8462').exists()",
        "code.coding.where(code = '8462').empty()",
        "code.coding.where(code = 'true').exists()",
        "code.coding.where(code = 'false').exists()",
        "code.coding.where(code = '1.50').exists()",
        "code.coding.where(code = '1.5').exists()",
        "code.coding.where(code = '0').exists()",
        "code.coding.where(code = '-1').exists()",
        "code.coding.where(system = '1' and code = '0').exists()",
        "category.where(text = 't').exists()",
        "category.coding.where(system = 'http://loinc.org' and code = '8462-4').exists()",
        "category.coding.where(code = '8462').exists()",
        "category.where(coding.where(code = '8462-4').exists()).exists()",
        "category.where(text = 't' and coding.where(system = 'http://loinc.org' and code = '8462').exists()).exists()",
        "category.where(coding.where(code = '8462').exists()).empty()",
        "component.code.coding.where(code = '8462-4').exists()",
        "component.code.coding.where(system = 'http://loinc.org' and code = '8462').exists()",
    ];
    for criterion in criteria {
        let matched = same_rows_in_both_forms(&client, tag, &where_view(criterion)).await;
        assert!(
            !matched.is_empty() && matched.len() < total,
            "PG {tag}: {criterion} matched {} of {total} documents; the comparison needs both \
             matching and non-matching ones",
            matched.len()
        );
    }
    for criterion in [
        "code.coding.where(code = '8462-4').exists()",
        "code.coding.where(system = 'http://loinc.org' and code = '8462').exists()",
    ] {
        let per_component =
            same_rows_in_both_forms(&client, tag, &component_column_view(criterion)).await;
        for hit in ["true", "false"] {
            assert!(
                // The compiled column is text.
                per_component
                    .iter()
                    .any(|row| row.contains(&format!(r#""hit": "{hit}""#))),
                "PG {tag}: {criterion} per component never returned {hit}; first rows: {:?}",
                per_component.iter().take(3).collect::<Vec<_>>()
            );
        }
    }

    // Number-like literals too long for a number guard. At the bound the
    // containment form is still used and agrees with the EXISTS form.
    let literals = long_number_literals();
    let criterion = |literal: &str| format!("code.coding.where(code = '{literal}').exists()");
    let (name, literal) = &literals[0];
    let at_bound = same_rows_in_both_forms(&client, tag, &where_view(&criterion(literal))).await;
    for stored in ["string", "number"] {
        assert!(
            has_id(&at_bound, &format!("{name}-as-a-{stored}")),
            "PG {tag}: {name} stored as a {stored} must match"
        );
    }
    assert_eq!(at_bound.len(), 2, "PG {tag}: {name}: {at_bound:?}");
    // Past it the query keeps the EXISTS form, so it has no number to cast:
    // a guard with these digits fails with "value overflows numeric format".
    for (name, literal) in &literals[1..] {
        let sql = compile_view_definition_dialect(
            &where_view(&criterion(literal)),
            SqlDialect::Postgres,
            FhirVersion::default_enabled(),
        )
        .expect("compile the view")
        .sql;
        assert!(
            !sql.contains("@>") && sql.contains("EXISTS (SELECT 1"),
            "PG {tag}: {name} must keep the EXISTS form"
        );
        let matched = rows(&client, &sql).await;
        let stored: &[&str] = if literal.len() <= 1_001 {
            &["string", "number"]
        } else {
            &["string"]
        };
        for stored_as in stored {
            assert!(
                has_id(&matched, &format!("{name}-as-a-{stored_as}")),
                "PG {tag}: {name} stored as a {stored_as} must match"
            );
        }
        assert_eq!(matched.len(), stored.len(), "PG {tag}: {name}");
    }
}

/// PostgreSQL 14 is the oldest supported version.
#[tokio::test]
async fn containment_matches_the_exists_form_on_nonconformant_json_pg14() {
    assert_containment_matches_exists("14-alpine").await;
}

#[tokio::test]
async fn containment_matches_the_exists_form_on_nonconformant_json_pg18() {
    assert_containment_matches_exists("18-alpine").await;
}

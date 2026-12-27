//! Limits on what one request may read, keep or build on PostgreSQL (#3994).
//!
//! Run with:
//!   `cargo test -p helios-hts --features postgres --test postgres_request_limits`

#![cfg(feature = "postgres")]

mod common;

use helios_hts::backends::PostgresTerminologyBackend;
use helios_hts::backends::postgres::schema;
use helios_hts::error::HtsError;
use helios_hts::import::BundleImportBackend;
use helios_hts::traits::{CodeSystemOperations, ConceptMapOperations, ValueSetOperations};
use helios_hts::types::{
    ExpandRequest, ExpandResponse, LookupRequest, LookupResponse, SubsumesRequest,
    SubsumptionOutcome, TranslateRequest, ValidateCodeRequest,
};
use helios_persistence::tenant::TenantContext;
use serde_json::{Value, json};

/// The limits under test, as documented in the README.
const MAX_TRANSLATE_MATCHES: i32 = 1000;
const MAX_LOOKUP_CHILDREN: i32 = 10_000;

struct Fixture {
    backend: PostgresTerminologyBackend,
    base: String,
}

impl Fixture {
    /// A backend with a code system `{base}cs`: the chain a > b > c.
    async fn new() -> Self {
        Self::on(common::pg_http_url().await).await
    }

    /// The same in a database of its own: every other backend that starts on a
    /// shared one rebuilds the closures a test leaves missing.
    async fn isolated() -> Self {
        Self::isolated_with("").await
    }

    /// [`Self::isolated`] with `options` for `CREATE DATABASE`.
    async fn isolated_with(options: &str) -> Self {
        let shared = common::pg_http_url().await;
        let db = format!("hts_{}", uuid::Uuid::new_v4().simple());
        let (client, connection) = tokio_postgres::connect(shared, tokio_postgres::NoTls)
            .await
            .expect("connect to create a database");
        tokio::spawn(connection);
        client
            .batch_execute(&format!("CREATE DATABASE {db} {options}"))
            .await
            .expect("create a database");
        let (base, _) = shared.rsplit_once('/').expect("database URL has a path");
        Self::on(&format!("{base}/{db}")).await
    }

    async fn on(url: &str) -> Self {
        let backend = PostgresTerminologyBackend::new(url)
            .await
            .expect("terminology backend");
        let base = format!("http://limits.{}/", uuid::Uuid::new_v4().simple());
        let fixture = Self { backend, base };
        fixture
            .import(json!({
                "resourceType": "CodeSystem",
                "url": fixture.url("cs"),
                "version": "1.0",
                "status": "active",
                "content": "complete",
                "concept": [{"code": "a", "concept": [{"code": "b", "concept": [{"code": "c"}]}]}]
            }))
            .await;
        fixture
    }

    fn url(&self, name: &str) -> String {
        format!("{}{name}", self.base)
    }

    async fn import(&self, resource: Value) {
        let bundle = json!({
            "resourceType": "Bundle",
            "type": "collection",
            "entry": [{"resource": resource}]
        });
        let stats = self
            .backend
            .import_bundle(&TenantContext::system(), bundle.to_string().as_bytes())
            .await
            .expect("import");
        assert!(stats.errors.is_empty(), "{:?}", stats.errors);
    }

    async fn sql(&self, sql: &str) -> u64 {
        let client = self.backend.pool().get().await.unwrap();
        client
            .execute(&sql.replace("{base}", &self.base), &[])
            .await
            .unwrap()
    }

    async fn system_id(&self) -> String {
        let client = self.backend.pool().get().await.unwrap();
        client
            .query_one(
                "SELECT id FROM code_systems WHERE url = $1",
                &[&self.url("cs")],
            )
            .await
            .unwrap()
            .get(0)
    }

    async fn expand(&self, req: ExpandRequest) -> Result<ExpandResponse, HtsError> {
        self.backend.expand(&TenantContext::system(), req).await
    }

    async fn lookup(&self, code: &str, properties: &[&str]) -> Result<LookupResponse, HtsError> {
        let req = LookupRequest {
            system: self.url("cs"),
            code: code.into(),
            properties: properties.iter().map(|p| p.to_string()).collect(),
            ..Default::default()
        };
        self.backend.lookup(&TenantContext::system(), req).await
    }

    async fn translate(&self, code: &str) -> Result<usize, HtsError> {
        let req = TranslateRequest {
            system: Some(self.url("cs")),
            code: code.into(),
            ..Default::default()
        };
        let answer = self.backend.translate(&TenantContext::system(), req).await;
        answer.map(|answer| answer.matches.len())
    }

    /// An inline ValueSet that includes the whole code system `times` over.
    fn whole_system(&self, times: usize) -> ExpandRequest {
        let include = vec![json!({"system": self.url("cs")}); times];
        ExpandRequest {
            value_set: Some(json!({"resourceType": "ValueSet", "compose": {"include": include}})),
            count: Some(1),
            ..Default::default()
        }
    }
}

#[tokio::test]
async fn translate_refuses_more_matches_than_the_limit() {
    let fixture = Fixture::new().await;
    fixture
        .import(json!({
            "resourceType": "ConceptMap",
            "url": fixture.url("cm"),
            "status": "active",
            "group": [{
                "source": fixture.url("cs"),
                "target": fixture.url("target"),
                "element": [{"code": "a", "target": [{"code": "t", "equivalence": "equivalent"}]}]
            }]
        }))
        .await;
    for (code, targets) in [
        ("full", MAX_TRANSLATE_MATCHES),
        ("over", MAX_TRANSLATE_MATCHES + 1),
    ] {
        fixture
            .sql(&format!(
                "INSERT INTO concept_map_elements
                     (map_id, source_system, source_code, target_system, target_code, equivalence)
                 SELECT id, '{{base}}cs', '{code}', '{{base}}target', 't' || i, 'equivalent'
                   FROM concept_maps, generate_series(1, {targets}) AS i
                  WHERE url = '{{base}}cm'"
            ))
            .await;
    }
    assert_eq!(
        fixture.translate("full").await.unwrap(),
        MAX_TRANSLATE_MATCHES as usize
    );
    let over = fixture.translate("over").await;
    assert!(matches!(over, Err(HtsError::TooCostly(_))), "{over:?}");
}

#[tokio::test]
async fn lookup_reads_children_only_when_asked_and_only_so_many() {
    let fixture = Fixture::new().await;
    fixture
        .sql(&format!(
            "INSERT INTO concept_hierarchy (system_id, parent_code, child_code)
             SELECT id, 'b', 'x' || i FROM code_systems, generate_series(1, {MAX_LOOKUP_CHILDREN}) AS i
              WHERE url = '{{base}}cs'"
        ))
        .await;
    let children = |answer: &LookupResponse| {
        answer
            .properties
            .iter()
            .filter(|p| p.code == "child")
            .count()
    };

    let every = fixture.lookup("b", &[]).await.unwrap();
    assert_eq!(children(&every), MAX_LOOKUP_CHILDREN as usize);
    let named = fixture.lookup("b", &["child"]).await;
    assert!(matches!(named, Err(HtsError::TooCostly(_))), "{named:?}");

    let parents = fixture.lookup("b", &["parent"]).await.unwrap();
    let codes: Vec<_> = parents.properties.iter().map(|p| p.code.as_str()).collect();
    assert_eq!(codes, ["parent"]);
    assert_eq!(children(&fixture.lookup("a", &["child"]).await.unwrap()), 1);
}

/// `count` pages through an expansion over the size limit, and all its pages
/// come from one computation: rows that change behind the cache are not seen.
#[tokio::test]
async fn an_expansion_over_the_size_limit_is_kept_for_its_next_page() {
    let fixture = Fixture::new().await;
    let page = |offset: u32| ExpandRequest {
        max_expansion_size: Some(2),
        persisted_expansion_limit: Some(2),
        offset: Some(offset),
        ..fixture.whole_system(1)
    };

    let first = fixture.expand(page(0)).await.unwrap();
    assert_eq!(
        (first.total, first.contains[0].code.as_str()),
        (Some(3), "a")
    );
    let sql = "DELETE FROM concepts USING code_systems s
                WHERE system_id = s.id AND s.url = '{base}cs' AND code = 'c'";
    assert_eq!(fixture.sql(sql).await, 1);
    let last = fixture.expand(page(2)).await.unwrap();
    assert_eq!((last.total, last.contains[0].code.as_str()), (Some(3), "c"));

    // A kept expansion still answers to the limit of each request.
    let whole = ExpandRequest {
        count: None,
        ..page(0)
    };
    let refused = fixture.expand(whole).await;
    assert!(
        matches!(refused, Err(HtsError::ExpansionTooCostly(_))),
        "{refused:?}"
    );
}

/// Without `count` the size limit applies to what the text filter leaves,
/// whether the expansion is computed, kept, or not shared at all.
#[tokio::test]
async fn the_size_limit_applies_to_what_the_filter_leaves() {
    let mut fixture = Fixture::new().await;
    let system = fixture.url("filtered");
    let concepts = ["x1", "x2", "y"].map(|code| json!({"code": code}));
    fixture
        .import(
            json!({"resourceType": "CodeSystem", "url": system, "status": "active",
            "content": "complete", "concept": concepts.to_vec()}),
        )
        .await;
    let compose = json!({"include": [{"system": system}]});
    fixture
        .import(
            json!({"resourceType": "ValueSet", "url": fixture.url("filtered-vs"),
            "status": "active", "compose": compose}),
        )
        .await;
    let url = |url: String| ExpandRequest {
        url: Some(url),
        ..Default::default()
    };
    let inline = ExpandRequest {
        value_set: Some(json!({"resourceType": "ValueSet", "compose": compose})),
        ..Default::default()
    };
    let requests = [
        ("implicit", url(format!("{system}?fhir_vs"))),
        ("stored", url(fixture.url("filtered-vs"))),
        ("inline", inline.clone()),
        (
            "active only",
            ExpandRequest {
                active_only: true,
                ..inline.clone()
            },
        ),
        (
            "not shared",
            ExpandRequest {
                tx_resources: vec![json!({"resourceType": "ValueSet", "url": "http://x/other"})],
                ..inline.clone()
            },
        ),
        (
            "tree",
            ExpandRequest {
                hierarchical: Some(true),
                ..inline
            },
        ),
    ];
    let cached = fixture.backend.clone();
    for backend in [cached.clone().with_expansion_cache_bytes(0), cached] {
        fixture.backend = backend;
        for (name, request) in &requests {
            let filtered = |filter: Option<&str>| ExpandRequest {
                filter: filter.map(str::to_string),
                max_expansion_size: Some(1),
                ..request.clone()
            };
            // The second time from memory, where there is one.
            for _ in 0..2 {
                let answer = fixture.expand(filtered(Some("Y"))).await;
                let answer = answer.unwrap_or_else(|e| panic!("{name}: {e}"));
                let codes: Vec<_> = answer.contains.iter().map(|c| c.code.as_str()).collect();
                assert_eq!((answer.total, codes), (Some(1), vec!["y"]), "{name}");
                for filter in [None, Some("x")] {
                    let refused = fixture.expand(filtered(filter)).await;
                    assert!(
                        matches!(refused, Err(HtsError::ExpansionTooCostly(_))),
                        "{name}, {filter:?}: {refused:?}"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn a_dated_request_is_not_answered_from_an_undated_one() {
    let fixture = Fixture::new().await;
    fixture
        .import(json!({
            "resourceType": "ValueSet",
            "url": fixture.url("vs"),
            "status": "active",
            "date": "2024-01-01",
            "compose": {"include": [{"system": fixture.url("cs")}]}
        }))
        .await;
    let dated = |date: Option<&str>| ExpandRequest {
        url: Some(fixture.url("vs")),
        date: date.map(str::to_string),
        ..Default::default()
    };
    assert_eq!(fixture.expand(dated(None)).await.unwrap().total, Some(3));
    let before = fixture.expand(dated(Some("2020-01-01"))).await;
    assert!(matches!(before, Err(HtsError::NotFound(_))), "{before:?}");
}

#[tokio::test]
async fn an_expansion_stops_loading_at_the_load_limit() {
    let mut fixture = Fixture::new().await;
    fixture.backend = fixture.backend.clone().with_expansion_load_limit(5);

    let once = fixture.expand(fixture.whole_system(1)).await.unwrap();
    assert_eq!((once.total, once.contains.len()), (Some(3), 1));

    let refused = |result: Result<ExpandResponse, HtsError>| {
        assert!(
            matches!(result, Err(HtsError::ExpansionTooCostly(_))),
            "{result:?}"
        );
    };
    refused(fixture.expand(fixture.whole_system(2)).await);

    // What an exclude or a filter loads counts too.
    let system = fixture.url("cs");
    for compose in [
        json!({"include": [{"system": &system}], "exclude": [{"system": &system}]}),
        json!({"include": vec![json!({
            "system": &system,
            "filter": [{"property": "concept", "op": "is-a", "value": "a"}]
        }); 2]}),
    ] {
        let mut request = fixture.whole_system(1);
        request.value_set = Some(json!({"resourceType": "ValueSet", "compose": compose}));
        refused(fixture.expand(request).await);
    }

    // A server configured for larger expansions may load more for them; a
    // request that only raises its own limit may not.
    let request = fixture.whole_system(2);
    let limited = |configured, requested| ExpandRequest {
        persisted_expansion_limit: Some(configured),
        max_expansion_size: Some(requested),
        ..request.clone()
    };
    let answer = fixture.expand(limited(1, 1)).await.unwrap();
    assert_eq!(answer.contains.len(), 1);
    fixture.backend = fixture.backend.clone().with_expansion_cache_bytes(0);
    refused(fixture.expand(limited(0, 1000)).await);
}

#[tokio::test]
async fn a_closure_over_the_row_limit_is_not_built() {
    let fixture = Fixture::new().await;
    let system = fixture.system_id().await;
    let mut client = fixture.backend.pool().get().await.unwrap();
    let rows = "SELECT COUNT(*) FROM concept_closure WHERE system_id = $1";

    let refused = schema::build_concept_closure_within(&mut client, &system, 5).await;
    assert!(
        matches!(refused, Err(HtsError::TooCostly(_))),
        "{refused:?}"
    );
    let kept: i64 = client.query_one(rows, &[&system]).await.unwrap().get(0);
    assert_eq!(kept, 6, "the import's closure is still there");

    schema::build_concept_closure_within(&mut client, &system, 6)
        .await
        .unwrap();
    let rebuilt: i64 = client.query_one(rows, &[&system]).await.unwrap().get(0);
    assert_eq!(rebuilt, 6);
}

/// An import whose hierarchy is refused stores nothing, and the finalize of a
/// deferred load reports the code system it leaves without a closure.
#[tokio::test]
async fn a_hierarchy_over_the_closure_limit_is_not_imported_silently() {
    let fixture = Fixture::isolated().await;
    let system = fixture.system_id().await;
    let backend = fixture.backend.clone().with_max_closure_rows(9);
    let bundle = json!({"resourceType": "Bundle", "type": "collection", "entry": [
        {"resource": {
            "resourceType": "CodeSystem",
            "url": fixture.url("cs"),
            "version": "1.0",
            "status": "active",
            "content": "complete",
            "concept": [{"code": "a", "concept": [{"code": "b", "concept": [
                {"code": "c", "concept": [{"code": "d"}]}
            ]}]}]
        }}
    ]})
    .to_string();
    let ctx = TenantContext::system();
    let count = async |table: &str| -> i64 {
        let client = fixture.backend.pool().get().await.unwrap();
        let sql = format!("SELECT COUNT(*) FROM {table} WHERE system_id = $1");
        client.query_one(&sql, &[&system]).await.unwrap().get(0)
    };

    let refused = backend.import_bundle(&ctx, bundle.as_bytes()).await;
    let Err(HtsError::TooCostly(reason)) = refused else {
        panic!("{refused:?}");
    };
    assert!(reason.contains(&fixture.url("cs")), "{reason}");
    assert_eq!(count("concepts").await, 3, "the bundle was rolled back");
    assert_eq!(count("concept_closure").await, 6);

    backend
        .import_bundle_deferred(&ctx, bundle.as_bytes())
        .await
        .unwrap();
    assert_eq!(count("concepts").await, 4);
    let refused = BundleImportBackend::rebuild_missing_closures(&backend).await;
    let Err(HtsError::TooCostly(reason)) = refused else {
        panic!("{refused:?}");
    };
    assert!(reason.contains(&fixture.url("cs|1.0")), "{reason}");
}

/// While the closure of a code system is refused, everything that reads it is
/// refused with the system's name, also what was answered before. `$subsumes`
/// walks the hierarchy itself here and keeps answering. Building the closure
/// later, or replacing the system, ends the refusals.
#[tokio::test]
async fn requests_that_need_a_refused_closure_are_refused() {
    let fixture = Fixture::isolated().await;
    let system = fixture.url("cs");
    let ctx = TenantContext::system();
    let hierarchy = |op: &str, code: &str| json!({"system": system, "filter": [{"property": "concept", "op": op, "value": code}]});
    let code_system = |url: &str, concept: Value| {
        json!({"resourceType": "CodeSystem", "url": url, "version": "1.0", "status": "active",
            "content": "complete", "concept": concept})
    };
    let other = fixture.url("other");
    fixture
        .import(code_system(&other, json!([{"code": "z"}])))
        .await;
    // Holds no concept of the refused system: only the exclude ties it to it.
    for (name, compose) in [
        ("is-a", json!({"include": [hierarchy("is-a", "a")]})),
        (
            "without",
            json!({"include": [{"system": other}], "exclude": [hierarchy("is-a", "a")]}),
        ),
    ] {
        fixture
            .import(json!({"resourceType": "ValueSet", "url": fixture.url(name),
                "status": "active", "compose": compose}))
            .await;
    }

    let implicit = format!("{system}?fhir_vs=isa/a");
    let stored = |url: &str, count: Option<u32>| ExpandRequest {
        url: Some(url.to_owned()),
        count,
        ..Default::default()
    };
    let inline = |op: &str, count: Option<u32>| ExpandRequest {
        value_set: Some(json!({"resourceType": "ValueSet",
            "compose": {"include": [hierarchy(op, "a")]}})),
        count,
        ..Default::default()
    };
    let mut expansions = vec![
        stored(&implicit, None),
        stored(&implicit, Some(1)),
        stored(&fixture.url("is-a"), None),
        stored(&fixture.url("without"), None),
    ];
    for op in ["is-a", "descendent-of", "is-not-a", "generalizes"] {
        expansions.extend([inline(op, None), inline(op, Some(1))]);
    }
    let validations = [
        (implicit.clone(), &system, "b"),
        (fixture.url("is-a"), &system, "b"),
        (fixture.url("without"), &other, "z"),
    ];
    let answers = async || -> Vec<Result<(), HtsError>> {
        let mut answers = Vec::new();
        for request in &expansions {
            answers.push(fixture.expand(request.clone()).await.map(drop));
        }
        for (url, system, code) in &validations {
            let request = ValidateCodeRequest {
                url: Some(url.clone()),
                system: Some(system.to_string()),
                code: code.to_string(),
                ..Default::default()
            };
            let answer = ValueSetOperations::validate_code(&fixture.backend, &ctx, request).await;
            answers.push(answer.map(|answer| assert!(answer.result, "{url}")));
        }
        answers
    };
    let all_answer = async || {
        for (i, answer) in answers().await.into_iter().enumerate() {
            assert!(answer.is_ok(), "{i}: {answer:?}");
        }
    };
    let all_refused = async || {
        for (i, answer) in answers().await.into_iter().enumerate() {
            let Err(HtsError::TooCostly(reason)) = answer else {
                panic!("{i}: {answer:?}");
            };
            assert!(reason.contains(&format!("'{system}|1.0'")), "{i}: {reason}");
        }
    };
    let limited = fixture.backend.clone().with_max_closure_rows(9);
    let load = async |concept: Value| {
        let bundle = json!({"resourceType": "Bundle", "type": "collection",
            "entry": [{"resource": code_system(&system, concept)}]});
        limited
            .import_bundle_deferred(&ctx, bundle.to_string().as_bytes())
            .await
            .unwrap();
        // Fills the caches with answers from the closure of the load before.
        answers().await;
        let refused = limited.rebuild_missing_closures().await;
        assert!(
            matches!(refused, Err(HtsError::TooCostly(_))),
            "{refused:?}"
        );
    };

    all_answer().await;
    let chain = json!([{"code": "a", "concept": [{"code": "b", "concept": [
        {"code": "c", "concept": [{"code": "d"}]}
    ]}]}]);
    load(chain.clone()).await;
    all_refused().await;
    let subsumes = SubsumesRequest {
        system: system.clone(),
        version: None,
        code_a: "a".into(),
        code_b: "d".into(),
    };
    let outcome = fixture.backend.subsumes(&ctx, subsumes).await.unwrap();
    assert_eq!(outcome.outcome, SubsumptionOutcome::Subsumes);
    assert!(fixture.lookup("d", &[]).await.is_ok());
    // A server that starts on this database builds what its own limit allows.
    assert_eq!(fixture.backend.rebuild_missing_closures().await.unwrap(), 1);
    all_answer().await;

    // One pair over the limit again, then the same concepts without a
    // hierarchy: there is nothing left to build.
    load(chain).await;
    all_refused().await;
    let flat = ["a", "b", "c", "d"].map(|code| json!({"code": code}));
    fixture
        .import(code_system(&system, flat.to_vec().into()))
        .await;
    for request in &expansions {
        fixture.expand(request.clone()).await.unwrap();
    }
}

/// A startup neither loads nor walks a hierarchy it has refused before, until
/// the system is written again or the limit is higher.
#[tokio::test]
async fn a_refused_closure_is_not_measured_again() {
    let fixture = Fixture::isolated().await;
    let system = fixture.system_id().await;
    let rebuild = async |limit: usize| {
        let backend = fixture.backend.clone().with_max_closure_rows(limit);
        BundleImportBackend::rebuild_missing_closures(&backend).await
    };
    let refused = async |limit: usize| {
        let Err(HtsError::TooCostly(reason)) = rebuild(limit).await else {
            panic!("not refused");
        };
        assert!(reason.contains(&fixture.url("cs|1.0")), "{reason}");
    };
    let sql = async |sql: &str| {
        let client = fixture.backend.pool().get().await.unwrap();
        client.execute(sql, &[&system]).await.unwrap()
    };
    let stale = "INSERT INTO concept_closure_stale (system_id) VALUES ($1)";

    // The first one has a closure from before, the second one none.
    sql(stale).await;
    refused(5).await;
    refused(4).await;
    assert_eq!(rebuild(6).await.unwrap(), 1, "a higher limit measures it");
    sql("DELETE FROM concept_closure WHERE system_id = $1").await;
    refused(5).await;

    // Small enough now, which only a walk could tell.
    sql("DELETE FROM concept_hierarchy WHERE system_id = $1 AND child_code = 'c'").await;
    refused(5).await;
    sql(stale).await;
    assert_eq!(rebuild(5).await.unwrap(), 1);
    assert_eq!(rebuild(5).await.unwrap(), 0);
}

/// Whatever answers a page (the computation, the stored rows, the memory, or
/// the closure read directly), it is cut from the same list: following the
/// pages gives every code once, in the order of the unpaged expansion.
#[tokio::test]
async fn every_page_of_an_expansion_comes_from_one_order() {
    // The closure is read in the order of the database's locale, in which `a`
    // comes before `B`.
    let locale = "TEMPLATE template0 LOCALE_PROVIDER icu ICU_LOCALE 'en-US'";
    let mut fixture = Fixture::isolated_with(locale).await;
    let system = fixture.url("order");
    // Neither in byte order, nor in the order of the locale.
    let codes = ["z", "B", "a", "a-c", "ab", "C", "1"];
    let children: Vec<_> = codes.iter().map(|code| json!({"code": code})).collect();
    fixture
        .import(
            json!({"resourceType": "CodeSystem", "url": system, "status": "active",
            "content": "complete", "concept": [{"code": "root", "concept": children}]}),
        )
        .await;
    let whole = json!({"system": system});
    let hierarchy = |op: &str| json!({"system": system, "filter": [{"property": "concept", "op": op, "value": "root"}]});
    let composes = [
        ("whole", json!({"include": [whole]})),
        (
            "twice",
            json!({"include": [hierarchy("descendent-of"), whole]}),
        ),
        ("is-a", json!({"include": [hierarchy("is-a")]})),
        ("below", json!({"include": [hierarchy("descendent-of")]})),
    ];
    let mut requests = vec![(
        "implicit",
        ExpandRequest {
            url: Some(format!("{system}?fhir_vs=isa/root")),
            ..Default::default()
        },
    )];
    for (name, compose) in &composes {
        fixture
            .import(json!({"resourceType": "ValueSet", "url": fixture.url(name),
                "status": "active", "compose": compose}))
            .await;
        requests.push((
            name,
            ExpandRequest {
                url: Some(fixture.url(name)),
                ..Default::default()
            },
        ));
        if *name != "twice" {
            requests.push((
                name,
                ExpandRequest {
                    value_set: Some(json!({"resourceType": "ValueSet", "compose": compose})),
                    ..Default::default()
                },
            ));
        }
    }
    let codes_of = |answer: ExpandResponse| -> Vec<String> {
        answer.contains.into_iter().map(|c| c.code).collect()
    };
    let cached = fixture.backend.clone();
    // The same without the memory: each page is read from the store.
    fixture.backend = cached.clone().with_expansion_cache_bytes(0);
    for (name, request) in requests {
        let paged = async |backend: &PostgresTerminologyBackend| {
            let ctx = TenantContext::system();
            let mut codes = Vec::new();
            let mut totals = std::collections::HashSet::new();
            loop {
                let request = ExpandRequest {
                    count: Some(1),
                    offset: Some(codes.len() as u32),
                    ..request.clone()
                };
                let page = backend.expand(&ctx, request).await.unwrap();
                totals.insert(page.total);
                if page.contains.is_empty() {
                    break;
                }
                codes.extend(codes_of(page));
            }
            let total = Some(codes.len() as u32);
            assert_eq!(totals, [total].into(), "{name}: {codes:?}");
            codes
        };
        let first = paged(&fixture.backend).await;
        assert_eq!(first, paged(&cached).await, "{name}, in memory");
        let unpaged = codes_of(fixture.expand(request.clone()).await.unwrap());
        assert_eq!(first, unpaged, "{name}, unpaged");
        assert_eq!(first, paged(&fixture.backend).await, "{name}, again");
        let distinct: std::collections::HashSet<_> = first.iter().collect();
        assert_eq!(distinct.len(), first.len(), "{name}: {first:?}");
        if name == "whole" {
            assert_eq!(first[1..], codes, "the order of the code system");
        }
    }

    // Rows stored before their order was are not served.
    let sql = "UPDATE value_set_expansions SET ord = NULL";
    assert!(fixture.sql(sql).await > 0);
    let request = ExpandRequest {
        url: Some(fixture.url("whole")),
        ..Default::default()
    };
    let again = codes_of(fixture.expand(request).await.unwrap());
    assert_eq!(again[1..], codes);
}

/// The setting reaches the cache: with no bytes, nothing is kept.
#[tokio::test]
async fn an_expansion_cache_without_bytes_keeps_nothing() {
    let mut fixture = Fixture::new().await;
    fixture.backend = fixture.backend.clone().with_expansion_cache_bytes(0);
    let request = fixture.whole_system(1);
    assert_eq!(
        fixture.expand(request.clone()).await.unwrap().total,
        Some(3)
    );
    let sql = "DELETE FROM concepts USING code_systems s
                WHERE system_id = s.id AND s.url = '{base}cs' AND code = 'c'";
    assert_eq!(fixture.sql(sql).await, 1);
    assert_eq!(fixture.expand(request).await.unwrap().total, Some(2));
}

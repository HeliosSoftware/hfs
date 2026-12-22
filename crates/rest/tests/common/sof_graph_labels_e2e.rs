//! Which labels the SQL of a dependency SQL View can read, and what a request
//! that names another table is told (#4031), end to end on any backend.
//!
//! Each case is one dependency graph. It runs through every way a graph
//! reaches the server ([`Route`]), and each must give the same answer. The
//! answer itself differs by engine where the engines differ: MongoDB and S3
//! read their views into an embedded SQLite database, SQLite and PostgreSQL
//! run the query in the primary database ([`Engine`]).
//!
//! Each backend's test binary includes this by `#[path]` next to
//! `sof_terminology_e2e.rs`, whose factory and [`Harness`] it uses, and
//! instantiates the scenarios with [`sof_graph_labels_e2e_suite!`].

#![allow(dead_code)]

use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::{TestResponse, TestServer};
use helios_sof::sqlquery::NativeDialect;
use serde_json::{Value, json};
use wiremock::MockServer;

use crate::sof_terminology_e2e::{
    self as e2e, CM_URL, Factory, Harness, VD_URL, VS_URL, view_definition, with_tenant,
};

/// `VD_URL` (from `Harness::seed`) has the three patients; this one only `p2`.
const JONES_URL: &str = "http://example.org/ViewDefinition/jones";

/// Where the Library's SQL runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Engine {
    /// MongoDB and S3: an embedded SQLite database per request.
    Embedded,
    Sqlite,
    Postgres,
}

impl Engine {
    fn of(h: &Harness) -> Self {
        match h.storage.sof_runner().unwrap().native_sql_dialect() {
            None => Engine::Embedded,
            Some(NativeDialect::Sqlite) => Engine::Sqlite,
            Some(NativeDialect::Postgres) => Engine::Postgres,
        }
    }

    /// `embedded` on MongoDB and S3, `native` on SQLite and PostgreSQL.
    fn pick(self, embedded: Want, native: Want) -> Want {
        match self {
            Engine::Embedded => embedded,
            Engine::Sqlite | Engine::Postgres => native,
        }
    }
}

/// How a graph is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    /// `$sql-run` with `subjectResource`, dependencies in storage.
    Run,
    /// `$sql-run` with `subjectCanonical`, everything in storage.
    RunCanonical,
    /// `$sql-run` with every artifact in the request (`context`).
    RunContext,
    /// `$sql-run` with `Prefer: peek` and a `_limit` no result reaches.
    Peek,
    /// `$sql-export`, as `Run`.
    Export,
    /// `$sql-export`, as `RunCanonical`.
    ExportCanonical,
    /// `$sql-export`, as `RunContext`.
    ExportContext,
}

const ROUTES: [Route; 7] = [
    Route::Run,
    Route::RunCanonical,
    Route::RunContext,
    Route::Peek,
    Route::Export,
    Route::ExportCanonical,
    Route::ExportContext,
];

impl Route {
    fn is_export(self) -> bool {
        matches!(
            self,
            Route::Export | Route::ExportCanonical | Route::ExportContext
        )
    }

    fn is_context(self) -> bool {
        matches!(self, Route::RunContext | Route::ExportContext)
    }
}

/// A SQL View Library; `id` gives its URL ([`url`]) and its `name` (`ViewV`).
struct SqlView {
    id: &'static str,
    sql: &'static str,
    deps: Vec<(&'static str, String)>,
}

enum Want {
    Rows(Value),
    /// The status and the whole text of the issue.
    Refused(StatusCode, String),
    /// As `Refused`, from resolving the graph: an export starts no job.
    RefusedAtKickOff(StatusCode, String),
}

struct Case {
    name: &'static str,
    sql: &'static str,
    deps: Vec<(&'static str, String)>,
    views: Vec<SqlView>,
    want: Want,
}

fn url(id: &str) -> String {
    format!("http://example.org/Library/{id}")
}

fn a() -> String {
    VD_URL.to_string()
}

fn b() -> String {
    JONES_URL.to_string()
}

fn view(id: &'static str, sql: &'static str, deps: &[(&'static str, String)]) -> SqlView {
    SqlView {
        id,
        sql,
        deps: deps.to_vec(),
    }
}

fn case(
    name: &'static str,
    sql: &'static str,
    deps: &[(&'static str, String)],
    views: Vec<SqlView>,
    want: Want,
) -> Case {
    Case {
        name,
        sql,
        deps: deps.to_vec(),
        views,
        want,
    }
}

/// SQL View `id` names `table`, a label of the graph it cannot read.
fn unreadable(id: &str, table: &str) -> Want {
    Want::Refused(
        StatusCode::BAD_REQUEST,
        format!(
            "SQL View '{}': table '{table}' is a label declared in this request's dependency \
             graph, but this SQL View cannot read it: it is the SQL View's own label, or the \
             label of an artifact that is not one of its dependencies; to read another \
             artifact, list it in this SQL View's own relatedArtifact (depends-on)",
            view_name(id)
        ),
    )
}

/// The native engines' refusal of a table no Library declares.
fn undeclared(view: Option<&str>, table: &str) -> Want {
    let prefix = view.map_or(String::new(), |id| {
        format!("SQL View '{}': ", view_name(id))
    });
    Want::Refused(
        StatusCode::BAD_REQUEST,
        format!(
            "{prefix}table '{table}' is not a label this Library declares in relatedArtifact \
             (depends-on), nor a CTE of this query"
        ),
    )
}

/// The native engines' refusal of a qualified table name.
fn qualified(view: &str, table: &str) -> Want {
    Want::Refused(
        StatusCode::BAD_REQUEST,
        format!(
            "SQL View '{}': table '{table}' is qualified; only the labels this Library declares \
             in relatedArtifact (depends-on) and its own CTEs can be read, by unqualified name",
            view_name(view)
        ),
    )
}

/// A database's own error, relayed.
fn database(message: String) -> Want {
    Want::Refused(StatusCode::UNPROCESSABLE_ENTITY, message)
}

fn sqlite_no_table(table: &str) -> Want {
    database(format!("SQLite error: no such table: {table}"))
}

fn two_spellings(first: &str, second: &str) -> Want {
    Want::RefusedAtKickOff(
        StatusCode::BAD_REQUEST,
        format!(
            "labels '{first}' and '{second}' are used for two different dependencies in this \
             request; SQL table names are compared without case, so each label must resolve to \
             exactly one artifact"
        ),
    )
}

fn one_spelling(label: &str) -> Want {
    Want::RefusedAtKickOff(
        StatusCode::BAD_REQUEST,
        format!(
            "label '{label}' is used for two different dependencies in this request; each label \
             must resolve to exactly one artifact"
        ),
    )
}

fn row_cap(label: &str, kind: &str, view: &str) -> Want {
    Want::Refused(
        StatusCode::UNPROCESSABLE_ENTITY,
        format!(
            "dependency '{label}' ({kind} {view}) exceeds 1-row limit: SQL queries materialize \
             each dependency in full before the query's WHERE runs. Narrow the dependency with \
             a ViewDefinition 'where', or raise HFS_SOF_SQLQUERY_MAX_SOURCE_ROWS_PER_VD."
        ),
    )
}

fn ids(ids: &[&str]) -> Want {
    Want::Rows(ids.iter().map(|id| json!({"patient_id": id})).collect())
}

fn view_name(id: &str) -> String {
    format!("View{}", id.to_uppercase())
}

/// The Library `id`, at [`url`]. A SQL View also gets a name.
fn library(id: &str, kind: &str, sql: &str, deps: &[(&str, String)]) -> Value {
    let mut library = e2e::library(id, Some(&url(id)), kind, sql, deps);
    if kind == "sql-view" {
        library["name"] = json!(view_name(id));
    }
    library
}

/// The ViewDefinition at `JONES_URL`.
fn jones() -> Value {
    let mut view = view_definition("jones", JONES_URL);
    view["where"] = json!([{"path": "name.family = 'Jones'"}]);
    view
}

/// A seeded backend: `h.tenant` stores every artifact a case needs, and
/// `context_tenant` only the patients, so there a graph can only come from
/// the request.
struct World {
    h: Harness,
    context_tenant: String,
    engine: Engine,
}

impl World {
    async fn start(factory: Factory, terminology: Option<&MockServer>) -> Option<Self> {
        let h = e2e::start(factory, terminology).await?;
        let engine = Engine::of(&h);
        let context_tenant = format!("{}-ctx", h.tenant);
        h.store(&h.tenant, jones()).await;
        h.seed_patients(&context_tenant).await;
        Some(World {
            h,
            context_tenant,
            engine,
        })
    }

    async fn put_library(&self, tenant: &str, library: &Value) {
        let response = self.h.put_library_in(tenant, library).await;
        assert!(response.status_code().is_success(), "{}", response.text());
    }

    /// Runs `case` through `routes` and adds each wrong answer to `wrong`.
    async fn check(
        &self,
        server: &TestServer,
        routes: &[Route],
        case: &Case,
        wrong: &mut Vec<String>,
    ) {
        let subject = library("subject", "sql-query", case.sql, &case.deps);
        let views: Vec<Value> = case
            .views
            .iter()
            .map(|v| library(v.id, "sql-view", v.sql, &v.deps))
            .collect();
        for library in views.iter().chain([&subject]) {
            self.put_library(&self.h.tenant, library).await;
        }
        let mut context = views;
        context.extend([view_definition("patients", VD_URL), jones()]);
        for &route in routes {
            let tenant = if route.is_context() {
                &self.context_tenant
            } else {
                &self.h.tenant
            };
            let got = send(server, tenant, route, &subject, &context).await;
            if let Err(why) = verify(&case.want, got) {
                wrong.push(format!("{} [{route:?}]: {why}", case.name));
            }
        }
    }

    /// Runs `cases` through every route, reporting all wrong answers at once.
    async fn check_all(&self, cases: &[Case]) {
        self.check_routes(&self.h.server, &ROUTES, cases).await;
    }

    async fn check_routes(&self, server: &TestServer, routes: &[Route], cases: &[Case]) {
        let mut wrong = Vec::new();
        for case in cases {
            self.check(server, routes, case, &mut wrong).await;
        }
        eprintln!(
            "{:?}: {} graphs, {} requests",
            self.engine,
            cases.len(),
            cases.len() * routes.len()
        );
        assert!(
            wrong.is_empty(),
            "{:?}: {} wrong answers\n{}",
            self.engine,
            wrong.len(),
            wrong.join("\n")
        );
    }

    /// A server that reads at most one row of each dependency. The cap is of
    /// the embedded engine; the native ones materialize nothing.
    fn one_row_server(&self) -> TestServer {
        self.h
            .server_with_config(|c| c.sof_sqlquery_max_source_rows_per_vd = 1)
    }
}

/// A final answer: the rows of a success or the issue of a failure.
#[derive(Debug)]
struct Answer {
    /// Whether a job was started, on the export routes.
    job: Option<bool>,
    status: StatusCode,
    rows: Option<Value>,
    code: String,
    text: String,
}

impl Answer {
    fn of(response: &TestResponse) -> Self {
        let status = response.status_code();
        let body: Value = serde_json::from_str(&response.text()).unwrap_or(Value::Null);
        let issue = &body["issue"][0];
        // A client error says it in `details.text`, a failed export job in
        // `diagnostics`, after the job and the subject it was for.
        let text = issue["details"]["text"]
            .as_str()
            .or_else(|| {
                let text = issue["diagnostics"].as_str()?;
                Some(match text.split_once("' failed: query 'graph': ") {
                    Some((job, text)) if job.starts_with("Export job '") => text,
                    _ => text,
                })
            })
            .unwrap_or_default();
        Answer {
            job: None,
            status,
            code: issue["code"].as_str().unwrap_or_default().to_string(),
            text: text.to_string(),
            rows: status.is_success().then_some(body),
        }
    }
}

/// Sends the graph to `tenant` and returns its answer. `context` is sent only
/// on the routes that carry it.
async fn send(
    server: &TestServer,
    tenant: &str,
    route: Route,
    subject: &Value,
    context: &[Value],
) -> Answer {
    let canonical = matches!(route, Route::RunCanonical | Route::ExportCanonical);
    let subject = if canonical {
        json!({"name": "subjectCanonical", "valueCanonical": subject["url"]})
    } else {
        json!({"name": "subjectResource", "resource": subject})
    };
    let (path, prefer, mut parameters) = if route.is_export() {
        let subject = json!({"name": "subject", "part": [
            {"name": "name", "valueString": "graph"}, subject
        ]});
        ("/$sql-export", "respond-async", vec![subject])
    } else {
        let format = json!({"name": "_format", "valueCode": "json"});
        ("/$sql-run", "peek=prefix, wait=20", vec![format, subject])
    };
    if route == Route::Peek {
        parameters.push(json!({"name": "_limit", "valueInteger": 50}));
    }
    if route.is_context() {
        let context = context.iter();
        parameters.extend(context.map(|r| json!({"name": "context", "resource": r})));
    }
    let mut request = with_tenant(server.post(path), tenant);
    if route.is_export() || route == Route::Peek {
        request = request.add_header(
            HeaderName::from_static("prefer"),
            HeaderValue::from_static(prefer),
        );
    }
    let response = request
        .json(&json!({"resourceType": "Parameters", "parameter": parameters}))
        .await;
    if !route.is_export() {
        return Answer::of(&response);
    }
    if response.status_code() != StatusCode::ACCEPTED {
        let started = response.headers().contains_key("content-location");
        return Answer {
            job: Some(started),
            ..Answer::of(&response)
        };
    }
    let result = e2e::finish_export(server, tenant, &response).await;
    let mut answer = Answer::of(&result);
    if let Some(manifest) = answer.rows.take() {
        let rows = e2e::export_rows(server, tenant, &manifest).await;
        answer.rows = Some(Value::Array(rows));
    }
    answer.job = Some(true);
    answer
}

fn verify(want: &Want, got: Answer) -> Result<(), String> {
    let (ok, wanted) = match want {
        Want::Rows(rows) => (
            got.status == StatusCode::OK && got.rows.as_ref() == Some(rows),
            format!("rows {rows}"),
        ),
        Want::Refused(status, text) | Want::RefusedAtKickOff(status, text) => (
            got.status == *status
                && got.text == *text
                && (*status != StatusCode::BAD_REQUEST || got.code == "invalid"),
            format!("{status} {text:?}"),
        ),
    };
    let job = !matches!(want, Want::RefusedAtKickOff(..));
    if ok && got.job.is_none_or(|started| started == job) {
        Ok(())
    } else {
        Err(format!(
            "want {wanted}, a job if exported: {job}\n    got {got:?}"
        ))
    }
}

/// A SQL View that names its own label or one it does not depend on.
pub async fn sql_view_reading_a_label_out_of_reach_is_told_so(factory: Factory) {
    let Some(w) = World::start(factory, None).await else {
        return;
    };
    let from_v = "SELECT * FROM v";
    let v_then_later = [("v", url("v")), ("later", b())];
    let mut cases = vec![
        case(
            "own label",
            "SELECT * FROM me",
            &[("me", url("v"))],
            vec![view("v", "SELECT * FROM me", &[])],
            unreadable("v", "me"),
        ),
        case(
            "own label in other case",
            "SELECT * FROM me",
            &[("Me", url("v"))],
            vec![view("v", "SELECT * FROM ME", &[])],
            unreadable("v", "ME"),
        ),
        case(
            "own label quoted as declared",
            "SELECT * FROM me",
            &[("Me", url("v"))],
            vec![view("v", "SELECT * FROM \"Me\"", &[])],
            unreadable("v", "\"Me\""),
        ),
        case(
            "own label quoted in other case",
            "SELECT * FROM me",
            &[("Me", url("v"))],
            vec![view("v", "SELECT * FROM \"ME\"", &[])],
            // PostgreSQL compares a quoted name with case: another table.
            if w.engine == Engine::Postgres {
                undeclared(Some("v"), "\"ME\"")
            } else {
                unreadable("v", "\"ME\"")
            },
        ),
        case(
            "second own label",
            "SELECT * FROM first",
            &[("first", url("v")), ("second", url("v"))],
            vec![view("v", "SELECT * FROM second", &[])],
            unreadable("v", "second"),
        ),
        case(
            "label of the SQL View that depends on it",
            "SELECT * FROM w",
            &[("w", url("w"))],
            vec![
                view("w", "SELECT * FROM v", &[("v", url("v"))]),
                view("v", "SELECT * FROM w", &[]),
            ],
            unreadable("v", "w"),
        ),
        case(
            "bad qualifier, and a label out of reach in FROM",
            from_v,
            &v_then_later,
            vec![view(
                "v",
                "SELECT later.* FROM enc JOIN later ON later.patient_id = enc.patient_id",
                &[("enc", a())],
            )],
            unreadable("v", "later"),
        ),
        case(
            "two SQL Views at fault: the first one is named",
            "SELECT * FROM v",
            &[("v", url("v")), ("w", url("w")), ("later", b())],
            vec![
                view("v", "SELECT * FROM v", &[]),
                view("w", "SELECT * FROM later", &[]),
            ],
            unreadable("v", "v"),
        ),
        case(
            "readable label declared after the SQL View",
            from_v,
            &[("v", url("v")), ("p", a())],
            vec![view("v", "SELECT patient_id FROM p", &[])],
            unreadable("v", "p"),
        ),
        case(
            "CTE of the same name, out of scope",
            from_v,
            &v_then_later,
            vec![view(
                "v",
                "SELECT x.id FROM (WITH later AS (SELECT 1 AS id) SELECT * FROM later) x \
                 CROSS JOIN later",
                &[],
            )],
            unreadable("v", "later"),
        ),
        // The refusal does not depend on what else the SQL contains: here a
        // name that the embedded engine runs and the native ones refuse.
        case(
            "after a schema-qualified label",
            from_v,
            &v_then_later,
            vec![view(
                "v",
                "SELECT e.patient_id FROM main.enc e JOIN later l ON l.patient_id = e.patient_id",
                &[("enc", a())],
            )],
            w.engine
                .pick(unreadable("v", "later"), qualified("v", "main.enc")),
        ),
        case(
            "after a stored SQLite table",
            from_v,
            &v_then_later,
            vec![view("v", "SELECT l.* FROM sqlite_master, later l", &[])],
            w.engine.pick(
                unreadable("v", "later"),
                undeclared(Some("v"), "sqlite_master"),
            ),
        ),
    ];
    // Wherever the SQL reads a table.
    for (name, sql) in [
        ("FROM", "SELECT * FROM later"),
        ("trailing semicolon", "SELECT * FROM later;"),
        ("aliased", "SELECT l.patient_id FROM later AS l"),
        (
            "EXISTS",
            "SELECT patient_id FROM enc WHERE EXISTS (SELECT 1 FROM later l)",
        ),
        (
            "IN",
            "SELECT patient_id FROM enc WHERE patient_id IN (SELECT patient_id FROM later)",
        ),
        (
            "scalar subquery",
            "SELECT patient_id, (SELECT count(*) FROM later) AS n FROM enc",
        ),
        (
            "JOIN",
            "SELECT enc.patient_id FROM enc JOIN later ON later.patient_id = enc.patient_id",
        ),
        (
            "LEFT JOIN",
            "SELECT e.patient_id FROM enc e LEFT JOIN later l ON l.patient_id = e.patient_id",
        ),
        ("comma join", "SELECT e.patient_id FROM enc e, later l"),
        ("derived table", "SELECT * FROM (SELECT * FROM later) x"),
        ("CTE", "WITH x AS (SELECT * FROM later) SELECT * FROM x"),
        (
            "UNION",
            "SELECT patient_id FROM enc UNION SELECT patient_id FROM later",
        ),
    ] {
        cases.push(case(
            name,
            from_v,
            &v_then_later,
            vec![view("v", sql, &[("enc", a())])],
            unreadable("v", "later"),
        ));
    }
    w.check_all(&cases).await;
}

/// The label of a ValueSet is a label like the others.
pub async fn sql_view_and_a_terminology_label(factory: Factory) {
    let ts = e2e::terminology_server().await;
    let Some(w) = World::start(factory, Some(&ts)).await else {
        return;
    };
    let cardio = || VS_URL.to_string();
    let cases = [
        case(
            "ValueSet label after the SQL View",
            "SELECT * FROM v",
            &[("v", url("v")), ("cardio", cardio())],
            vec![view("v", "SELECT code FROM cardio", &[])],
            unreadable("v", "cardio"),
        ),
        case(
            "own label, with a readable ValueSet",
            "SELECT * FROM v",
            &[("v", url("v"))],
            vec![view(
                "v",
                "SELECT * FROM cardio JOIN v ON v.code = cardio.code",
                &[("cardio", cardio())],
            )],
            unreadable("v", "v"),
        ),
        case(
            "ConceptMap label after the SQL View",
            "SELECT * FROM v",
            &[("v", url("v")), ("icd", CM_URL.to_string())],
            vec![view("v", "SELECT target_code FROM icd", &[])],
            unreadable("v", "icd"),
        ),
        case(
            "readable ConceptMap label",
            "SELECT patient_id FROM v ORDER BY patient_id",
            &[("v", url("v"))],
            vec![view(
                "v",
                "SELECT source_code AS patient_id FROM ICD",
                &[("icd", CM_URL.to_string())],
            )],
            ids(&["p1", "p2"]),
        ),
        case(
            "ConceptMap and ValueSet under one name",
            "SELECT * FROM codes",
            &[("codes", cardio()), ("Codes", CM_URL.to_string())],
            vec![],
            two_spellings("codes", "Codes"),
        ),
        case(
            "ValueSet and ViewDefinition under one name",
            "SELECT * FROM enc",
            &[("Enc", a()), ("enc", cardio())],
            vec![],
            two_spellings("Enc", "enc"),
        ),
        case(
            "one ValueSet under two spellings",
            "SELECT p.patient_id FROM pts p JOIN cardio c ON c.code = p.patient_id \
             JOIN v ON v.code = p.patient_id ORDER BY p.patient_id",
            &[("pts", a()), ("Cardio", cardio()), ("v", url("v"))],
            vec![view(
                "v",
                "SELECT code FROM CARDIO",
                &[("CARDIO", cardio())],
            )],
            ids(&["p1", "p3"]),
        ),
    ];
    w.check_all(&cases).await;
}

/// SQL that names a table which is no label out of reach.
pub async fn other_wrong_tables_keep_their_own_error(factory: Factory) {
    let Some(w) = World::start(factory, None).await else {
        return;
    };
    let from_me = "SELECT * FROM me";
    // An undeclared table: the embedded engine relays SQLite's error, the
    // native engines refuse the SQL before it runs.
    let mut cases = vec![
        case(
            "undeclared table in a SQL View",
            from_me,
            &[("me", url("v"))],
            vec![view("v", "SELECT * FROM nowhere", &[])],
            w.engine
                .pick(sqlite_no_table("nowhere"), undeclared(Some("v"), "nowhere")),
        ),
        case(
            "undeclared table before a label out of reach",
            from_me,
            &[("me", url("v")), ("later", b())],
            vec![view("v", "SELECT 1 AS x FROM nowhere, later", &[])],
            w.engine
                .pick(sqlite_no_table("nowhere"), undeclared(Some("v"), "nowhere")),
        ),
        case(
            "qualified own label",
            from_me,
            &[("me", url("v"))],
            vec![view("v", "SELECT * FROM main.me", &[])],
            w.engine
                .pick(sqlite_no_table("main.me"), qualified("v", "main.me")),
        ),
    ];
    let no_function = |engine: &str| {
        Want::Refused(
            StatusCode::BAD_REQUEST,
            format!(
                "SQL View 'ViewV': function 'later' is not available to SQL Queries on {engine}"
            ),
        )
    };
    cases.push(case(
        "label called as a table function",
        from_me,
        &[("me", url("v")), ("later", b())],
        vec![view("v", "SELECT * FROM later(1)", &[])],
        match w.engine {
            Engine::Embedded => sqlite_no_table("later"),
            Engine::Sqlite => no_function("SQLite"),
            Engine::Postgres => no_function("PostgreSQL"),
        },
    ));
    // A qualifier that names nothing in FROM.
    for (sql, qualifier, postgres) in [
        (
            "SELECT enc.* FROM enc e",
            "enc",
            "invalid reference to FROM-clause entry for table \"enc\"",
        ),
        (
            "SELECT later.* FROM enc",
            "later",
            "missing FROM-clause entry for table \"later\"",
        ),
        (
            "SELECT me.* FROM enc",
            "me",
            "missing FROM-clause entry for table \"me\"",
        ),
        (
            "SELECT ME.* FROM enc",
            "ME",
            "missing FROM-clause entry for table \"me\"",
        ),
        // The label is read only in text that is not SQL.
        (
            "SELECT later.* FROM enc /* FROM later */ -- JOIN later",
            "later",
            "missing FROM-clause entry for table \"later\"",
        ),
        (
            "SELECT later.*, 'x FROM later' AS x FROM enc",
            "later",
            "missing FROM-clause entry for table \"later\"",
        ),
    ] {
        cases.push(case(
            sql,
            from_me,
            &[("me", url("v")), ("later", b())],
            vec![view("v", sql, &[("enc", a())])],
            match w.engine {
                Engine::Embedded | Engine::Sqlite => sqlite_no_table(qualifier),
                Engine::Postgres => {
                    database(format!("PostgreSQL error: {postgres} (SQLSTATE 42P01)"))
                }
            },
        ));
    }
    w.check_all(&cases).await;
}

/// The tables a subject reads. `$sql-run` checks them against the subject's own
/// labels before it resolves the graph, on every engine; `$sql-export` leaves
/// them to the engine, where the subject can read every label of the graph.
pub async fn subject_tables_are_checked_by_run_and_not_by_export(factory: Factory) {
    let Some(w) = World::start(factory, None).await else {
        return;
    };
    let undeclared_table = |want| {
        case(
            "undeclared table in the subject",
            "SELECT * FROM nowhere",
            &[("enc", a())],
            vec![],
            want,
        )
    };
    let label_of_a_sql_view = |want| {
        case(
            "label only the subject's SQL View declares",
            "SELECT patient_id FROM enc ORDER BY patient_id",
            &[("v", url("v"))],
            vec![view("v", "SELECT * FROM enc", &[("enc", a())])],
            want,
        )
    };
    let unknown = |table: &str, column: usize| {
        Want::Refused(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "unknown table '{table}' at Line: 1, Column: {column}; declare it as a \
                 relatedArtifact depends-on label or fix the name"
            ),
        )
    };
    let (exports, runs): (Vec<Route>, Vec<Route>) =
        ROUTES.into_iter().partition(|route| route.is_export());
    let cases = [
        undeclared_table(unknown("nowhere", 15)),
        label_of_a_sql_view(unknown("enc", 24)),
    ];
    w.check_routes(&w.h.server, &runs, &cases).await;
    let by_engine = w
        .engine
        .pick(sqlite_no_table("nowhere"), undeclared(None, "nowhere"));
    let cases = [
        undeclared_table(by_engine),
        label_of_a_sql_view(ids(&["p1", "p2", "p3"])),
    ];
    w.check_routes(&w.h.server, &exports, &cases).await;
}

/// Labels a SQL View may read, and names that hide a label.
pub async fn sql_view_reads_what_it_may(factory: Factory) {
    let Some(w) = World::start(factory, None).await else {
        return;
    };
    let cases = [
        case(
            "own dependency",
            "SELECT patient_id FROM v ORDER BY patient_id",
            &[("v", url("v"))],
            vec![view("v", "SELECT * FROM enc", &[("enc", a())])],
            ids(&["p1", "p2", "p3"]),
        ),
        case(
            "label defined before it, not its own dependency",
            "SELECT patient_id FROM v ORDER BY patient_id",
            &[("p", a()), ("v", url("v"))],
            vec![view("v", "SELECT patient_id FROM p", &[])],
            ids(&["p1", "p2", "p3"]),
        ),
        case(
            "CTE with its own label's name",
            "SELECT * FROM me",
            &[("me", url("v"))],
            vec![view(
                "v",
                "WITH me AS (SELECT 'x' AS patient_id) SELECT * FROM me",
                &[],
            )],
            ids(&["x"]),
        ),
        case(
            "CTE with a later label's name",
            "SELECT v.patient_id FROM v",
            &[("v", url("v")), ("later", b())],
            vec![view(
                "v",
                "WITH later AS (SELECT 'x' AS patient_id) SELECT * FROM later",
                &[],
            )],
            ids(&["x"]),
        ),
        // SQLite sees every CTE of a WITH from each of them, so the embedded
        // engine reads the CTE. PostgreSQL would look for a stored table, and
        // both native engines refuse it.
        case(
            "CTE with a later label's name, read before it is defined",
            "SELECT v.patient_id FROM v",
            &[("v", url("v")), ("later", b())],
            vec![view(
                "v",
                "WITH y AS (SELECT * FROM later), later AS (SELECT 'x' AS patient_id) \
                 SELECT * FROM y",
                &[],
            )],
            w.engine.pick(
                ids(&["x"]),
                Want::Refused(
                    StatusCode::BAD_REQUEST,
                    "SQL View 'ViewV': CTE 'y' reads 'later' before 'later' is defined; reorder \
                     the CTEs, rename one, or use WITH RECURSIVE"
                        .to_string(),
                ),
            ),
        ),
        case(
            "dependency of its dependency",
            "SELECT patient_id FROM w ORDER BY patient_id",
            &[("w", url("w"))],
            vec![
                view(
                    "w",
                    "SELECT v.patient_id FROM v JOIN enc ON enc.patient_id = v.patient_id",
                    &[("v", url("v"))],
                ),
                view("v", "SELECT * FROM enc", &[("enc", b())]),
            ],
            ids(&["p2"]),
        ),
        case(
            "one artifact under two labels, read by two SQL Views",
            "SELECT v.patient_id FROM v JOIN w ON w.patient_id = v.patient_id \
             JOIN a ON a.patient_id = w.patient_id ORDER BY v.patient_id",
            &[("a", a()), ("v", url("v")), ("w", url("w"))],
            vec![
                view("v", "SELECT patient_id FROM a", &[("a", a())]),
                view("w", "SELECT patient_id FROM b", &[("b", a())]),
            ],
            ids(&["p1", "p2", "p3"]),
        ),
    ];
    w.check_all(&cases).await;
}

/// Labels that differ only in case are one table name.
pub async fn labels_are_compared_without_case(factory: Factory) {
    let Some(w) = World::start(factory, None).await else {
        return;
    };
    let cases = [
        case(
            "two artifacts",
            "SELECT * FROM enc",
            &[("Enc", a()), ("enc", b())],
            vec![],
            two_spellings("Enc", "enc"),
        ),
        case(
            "two artifacts, the other order",
            "SELECT * FROM enc",
            &[("enc", b()), ("Enc", a())],
            vec![],
            two_spellings("enc", "Enc"),
        ),
        case(
            "a SQL View's dependency and the subject's",
            "SELECT * FROM v",
            &[("Enc", a()), ("v", url("v"))],
            vec![view("v", "SELECT * FROM ENC", &[("ENC", b())])],
            two_spellings("Enc", "ENC"),
        ),
        case(
            "a SQL View and its own dependency",
            "SELECT * FROM enc",
            &[("Enc", url("v"))],
            vec![view("v", "SELECT * FROM enc", &[("enc", a())])],
            two_spellings("enc", "Enc"),
        ),
        case(
            "two artifacts under one spelling",
            "SELECT * FROM x",
            &[("x", a()), ("v", url("v"))],
            vec![view("v", "SELECT * FROM x", &[("x", b())])],
            one_spelling("x"),
        ),
        case(
            "one spelling twice in one Library",
            "SELECT * FROM x",
            &[("x", a()), ("x", b())],
            vec![],
            Want::RefusedAtKickOff(
                StatusCode::UNPROCESSABLE_ENTITY,
                "duplicate depends-on label 'x'".to_string(),
            ),
        ),
        case(
            "one artifact, every declared spelling, quoted or not",
            "SELECT x.patient_id FROM \"Enc\" x JOIN \"ENC\" y ON y.patient_id = x.patient_id \
             JOIN enc z ON z.patient_id = x.patient_id JOIN v ON v.patient_id = x.patient_id \
             ORDER BY x.patient_id",
            &[("Enc", a()), ("v", url("v"))],
            vec![view("v", "SELECT * FROM \"ENC\"", &[("ENC", a())])],
            ids(&["p1", "p2", "p3"]),
        ),
        case(
            "one artifact twice in one Library",
            "SELECT patient_id FROM enc ORDER BY patient_id",
            &[("Enc", a()), ("enc", a())],
            vec![],
            ids(&["p1", "p2", "p3"]),
        ),
        // The columns read from storage are found through any spelling.
        case(
            "projection through another spelling",
            "SELECT e.family FROM ENC e ORDER BY e.family",
            &[("Enc", a())],
            vec![],
            Want::Rows(json!([{"family": "Brown"}, {"family": "Jones"}, {"family": "Smith"}])),
        ),
        case(
            "filter in the subject over a SQL View",
            "SELECT patient_id FROM v WHERE patient_id = 'p1'",
            &[("v", url("v"))],
            vec![view("v", "SELECT * FROM enc", &[("Enc", a())])],
            ids(&["p1"]),
        ),
    ];
    w.check_all(&cases).await;
}

/// The row cap of the embedded engine, and the filters that keep a dependency
/// under it. The native engines have no such cap and answer with the rows.
pub async fn label_spelling_and_the_row_cap(factory: Factory) {
    let Some(w) = World::start(factory, None).await else {
        return;
    };
    let p1 = "SELECT patient_id FROM enc WHERE patient_id = 'p1'";
    let quoted = "SELECT patient_id FROM \"enc\" WHERE patient_id = 'p1'";
    let cases = [
        case("filter", p1, &[("enc", a())], vec![], ids(&["p1"])),
        case(
            "filter through another spelling",
            p1,
            &[("Enc", a())],
            vec![],
            ids(&["p1"]),
        ),
        case(
            "filter over one artifact under two spellings",
            p1,
            &[("Enc", a()), ("enc", a())],
            vec![],
            ids(&["p1"]),
        ),
        case(
            "filter over two spellings, neither the SQL's",
            p1,
            &[("Enc", a()), ("ENC", a())],
            vec![],
            ids(&["p1"]),
        ),
        case(
            "filter over two spellings, qualified and quoted",
            "SELECT e.patient_id FROM \"enc\" e WHERE e.patient_id = 'p1'",
            &[("Enc", a()), ("enc", a())],
            vec![],
            ids(&["p1"]),
        ),
        // A name quoted in a spelling no Library declares is not matched to
        // the label when filters are moved, so the dependency is read in full.
        case(
            "filter through an undeclared quoted spelling",
            quoted,
            &[("Enc", a())],
            vec![],
            w.engine
                .pick(row_cap("Enc", "ViewDefinition", VD_URL), ids(&["p1"])),
        ),
        case(
            "filter over two spellings, quoted in a third",
            quoted,
            &[("Enc", a()), ("ENC", a())],
            vec![],
            w.engine
                .pick(row_cap("ENC", "ViewDefinition", VD_URL), ids(&["p1"])),
        ),
        // A SQL View reads its dependencies in full, so no filter moves in a
        // graph that has one.
        case(
            "filter over a SQL View",
            "SELECT patient_id FROM v WHERE patient_id = 'p1'",
            &[("v", url("v"))],
            vec![view("v", "SELECT * FROM enc", &[("enc", a())])],
            w.engine
                .pick(row_cap("enc", "ViewDefinition", VD_URL), ids(&["p1"])),
        ),
        case(
            "filter over a dependency that a SQL View also has",
            p1,
            &[("enc", a()), ("v", url("v"))],
            vec![view("v", "SELECT * FROM enc", &[("enc", a())])],
            w.engine
                .pick(row_cap("enc", "ViewDefinition", VD_URL), ids(&["p1"])),
        ),
        case(
            "two labels that are two tables",
            p1,
            &[("enc", a()), ("other", a())],
            vec![],
            w.engine
                .pick(row_cap("enc", "ViewDefinition", VD_URL), ids(&["p1"])),
        ),
        case(
            "SQL View over the cap",
            "SELECT patient_id FROM v ORDER BY patient_id",
            &[("j", b()), ("v", url("v"))],
            vec![view(
                "v",
                "SELECT patient_id FROM j UNION ALL SELECT 'x' AS patient_id",
                &[("j", b())],
            )],
            w.engine
                .pick(row_cap("v", "SQL View", "ViewV"), ids(&["p2", "x"])),
        ),
        // The dependency is read before the SQL View that is at fault.
        case(
            "label out of reach after a dependency over the cap",
            "SELECT * FROM v",
            &[("enc", a()), ("v", url("v"))],
            vec![view("v", "SELECT * FROM v", &[])],
            w.engine.pick(
                row_cap("enc", "ViewDefinition", VD_URL),
                unreadable("v", "v"),
            ),
        ),
    ];
    // A peek reads a slice of each dependency, so it never reaches the cap.
    let routes: Vec<Route> = ROUTES.into_iter().filter(|r| *r != Route::Peek).collect();
    w.check_routes(&w.one_row_server(), &routes, &cases).await;
}

/// A graph is resolved in the request's tenant only, on every route.
pub async fn sql_views_of_another_tenant_are_not_read(factory: Factory) {
    let Some(w) = World::start(factory, None).await else {
        return;
    };
    let (mine, other) = (&w.h.tenant, &format!("{}-other", w.h.tenant));
    let patient = json!({"resourceType": "Patient", "id": "o1", "name": [{"family": "Other"}]});
    w.h.store(other, patient).await;
    w.h.store(other, view_definition("patients", VD_URL)).await;
    let subject = library(
        "subject",
        "sql-query",
        "SELECT patient_id FROM v",
        &[("v", url("v"))],
    );
    // One URL: a SQL View that cannot run in one tenant, and one that can.
    let my_view = library("v", "sql-view", "SELECT * FROM v", &[]);
    let their_view = library("v", "sql-view", "SELECT * FROM enc", &[("enc", a())]);
    for library in [&my_view, &subject] {
        w.put_library(mine, library).await;
    }
    w.put_library(other, &subject).await;

    let mut wrong = Vec::new();
    let mut check = |step: &str, route: Route, want: &Want, got: Answer| {
        if let Err(why) = verify(want, got) {
            wrong.push(format!("{step} [{route:?}]: {why}"));
        }
    };
    let missing = Want::RefusedAtKickOff(
        StatusCode::NOT_FOUND,
        format!(
            "Could not find the resource 'ViewDefinition or Library/{}'.",
            url("v")
        ),
    );
    let theirs = ids(&["o1"]);
    let server = &w.h.server;
    for route in ROUTES {
        let got = send(server, other, route, &subject, &[]).await;
        check("not stored here", route, &missing, got);
        if route.is_context() {
            let got = send(
                server,
                other,
                route,
                &subject,
                std::slice::from_ref(&their_view),
            )
            .await;
            check("sent in the request", route, &theirs, got);
        }
    }
    w.put_library(other, &their_view).await;
    for route in ROUTES {
        let got = send(server, other, route, &subject, &[]).await;
        check("stored in both", route, &theirs, got);
        let got = send(server, mine, route, &subject, &[]).await;
        check("stored in both, mine", route, &unreadable("v", "v"), got);
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Instantiates every scenario as a `#[tokio::test]` over `$factory`, as
/// `sof_terminology_e2e_suite!` does.
#[macro_export]
macro_rules! sof_graph_labels_e2e_suite {
    ($factory:path) => {
        $crate::sof_graph_labels_e2e_suite!(@each $factory;
            sql_view_reading_a_label_out_of_reach_is_told_so,
            sql_view_and_a_terminology_label,
            other_wrong_tables_keep_their_own_error,
            subject_tables_are_checked_by_run_and_not_by_export,
            sql_view_reads_what_it_may,
            labels_are_compared_without_case,
            label_spelling_and_the_row_cap,
            sql_views_of_another_tenant_are_not_read,
        );
    };
    (@each $factory:path; $($name:ident),* $(,)?) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn $name() {
                $crate::sof_graph_labels_e2e::$name(|terminology| {
                    Box::pin($factory(terminology))
                })
                .await;
            }
        )*
    };
}

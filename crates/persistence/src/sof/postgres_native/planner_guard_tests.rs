//! The planner guard against a real PostgreSQL: what it sets, that the
//! settings end with the statement's transaction, that a `patient` filter
//! leaves the planner alone, and what it changes in a plan of the shape the
//! compiled view SQL has.

use super::*;
use testcontainers::ImageExt;
use testcontainers::runners::AsyncRunner;
use testcontainers_modules::postgres::Postgres;
use tokio::sync::OnceCell;
use tokio_postgres::NoTls;

struct SharedPg {
    host: String,
    port: u16,
    /// Kept alive for the test binary; the `container_cleanup` exit hook
    /// removes it at process exit.
    _container: testcontainers::ContainerAsync<Postgres>,
}

static SHARED_PG: OnceCell<SharedPg> = OnceCell::const_new();

async fn connect() -> tokio_postgres::Client {
    let pg = SHARED_PG
        .get_or_init(|| async {
            let run_id = std::env::var("GITHUB_RUN_ID").unwrap_or_default();
            let container = crate::container_cleanup::with_cleanup_label(
                Postgres::default()
                    .with_tag("16-alpine")
                    .with_label("github.run_id", &run_id),
            )
            .start()
            .await
            .expect("start PostgreSQL container");
            let host = container.get_host().await.expect("host").to_string();
            let port = container.get_host_port_ipv4(5432).await.expect("port");
            SharedPg {
                host,
                port,
                _container: container,
            }
        })
        .await;
    let (client, connection) = tokio_postgres::connect(
        &format!(
            "host={} port={} dbname=postgres user=postgres password=postgres",
            pg.host, pg.port
        ),
        NoTls,
    )
    .await
    .expect("connect to PostgreSQL");
    tokio::spawn(connection);
    client
}

async fn show(client: &tokio_postgres::Client, setting: &str) -> String {
    client
        .query_one(&format!("SHOW {setting}"), &[])
        .await
        .expect("SHOW")
        .get(0)
}

/// `enable_nestloop` and `jit` as the statement sees them, through `execute`.
async fn settings_seen_by_the_statement(
    client: &mut tokio_postgres::Client,
    filters: &ViewFilters,
    peek: bool,
) -> Vec<Option<Value>> {
    let tx = client
        .build_transaction()
        .read_only(true)
        .start()
        .await
        .expect("begin");
    apply_planner_guard(&tx, filters, peek)
        .await
        .expect("guard");
    let timeout = Duration::from_secs(30);
    let peek_deadline = peek.then(|| Instant::now() + timeout);
    let result = match execute(
        &tx,
        "SELECT current_setting('enable_nestloop') AS nestloop, \
         current_setting('jit') AS jit",
        Vec::new(),
        10,
        timeout,
        peek_deadline,
        30,
        PeekOrder::Preserve,
    )
    .await
    {
        Ok(result) => result,
        Err(Failure::Postgres(e)) => panic!("the statement fails: {e}"),
        Err(Failure::Query(e)) => panic!("the statement fails: {e}"),
    };
    tx.rollback().await.expect("rollback");
    result.rows.into_iter().next().expect("one row")
}

fn text(value: &str) -> Option<Value> {
    Some(Value::String(value.to_string()))
}

#[tokio::test]
async fn the_guard_holds_for_the_statement_and_ends_with_its_transaction() {
    let mut client = connect().await;
    assert_eq!(show(&client, "enable_nestloop").await, "on");
    assert_eq!(show(&client, "jit").await, "on");

    let seen = settings_seen_by_the_statement(&mut client, &ViewFilters::default(), false).await;
    // The test image is PostgreSQL 16: JIT goes off with nested loops.
    assert_eq!(seen, vec![text("off"), text("off")]);

    // The connection keeps its own settings after the transaction.
    assert_eq!(show(&client, "enable_nestloop").await, "on");
    assert_eq!(show(&client, "jit").await, "on");
}

#[tokio::test]
async fn a_patient_filter_leaves_the_planner_alone() {
    let mut client = connect().await;
    let filters = ViewFilters {
        patient: vec!["Patient/1".to_string()],
        ..Default::default()
    };
    let seen = settings_seen_by_the_statement(&mut client, &filters, false).await;
    assert_eq!(seen, vec![text("on"), text("on")]);
}

#[tokio::test]
async fn a_peek_statement_leaves_enable_nestloop_on() {
    let mut client = connect().await;
    let seen = settings_seen_by_the_statement(&mut client, &ViewFilters::default(), true).await;
    assert_eq!(seen, vec![text("on"), text("on")]);
}

/// Two "views" in the shape flat views compile to: every column an
/// expression over the one-row `LATERAL (… OFFSET 0)` subquery, the second
/// grouped by that column, joined on it as a SQL Query would. On PostgreSQL
/// 16 the planner estimates one group and, unguarded, loops over it.
const VIEW_COLUMN_JOIN: &str = "SELECT count(b.n) FROM \
    (SELECT r.k FROM generate_series(1, 50000) AS g(i) \
       CROSS JOIN LATERAL (SELECT g.i::text AS k OFFSET 0) r) a \
    JOIN \
    (SELECT r.k, count(*) AS n FROM generate_series(1, 50000) AS g(i) \
       CROSS JOIN LATERAL (SELECT g.i::text AS k OFFSET 0) r GROUP BY r.k) b \
    ON b.k = a.k";

/// Node type of the join between the two "views": the topmost join node of
/// the statement's plan. The joins of each view with its `LATERAL`
/// subquery sit below it.
async fn views_join(tx: &tokio_postgres::Transaction<'_>) -> String {
    fn topmost_join(node: &Value) -> Option<String> {
        if node.get("Join Type").is_some() {
            return node
                .get("Node Type")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        node.get("Plans")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find_map(topmost_join)
    }
    let plan: Value = tx
        .query_one(&format!("EXPLAIN (FORMAT JSON) {VIEW_COLUMN_JOIN}"), &[])
        .await
        .expect("EXPLAIN")
        .get(0);
    topmost_join(&plan[0]["Plan"]).expect("a join between the views")
}

#[tokio::test]
async fn a_join_on_view_columns_is_hashed_or_merged_under_the_guard() {
    let mut client = connect().await;
    let tx = client.transaction().await.expect("begin");

    // The one-group estimate makes the unguarded plan a nested loop that
    // compares every row with every group (checked on PostgreSQL 16).
    let kind = views_join(&tx).await;
    assert_eq!(kind, "Nested Loop", "unguarded plan");

    apply_planner_guard(&tx, &ViewFilters::default(), false)
        .await
        .expect("guard");
    let kind = views_join(&tx).await;
    assert!(
        kind == "Hash Join" || kind == "Merge Join",
        "guarded plan joins with {kind}"
    );
    tx.rollback().await.expect("rollback");
}

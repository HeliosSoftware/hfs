//! Transaction-scoped JIT threshold and peek settings against real PostgreSQL:
//! `jit_above_cost`, `jit_inline_above_cost`, and `jit_optimize_above_cost` are
//! raised to `50_000_000` across PostgreSQL 16 and 18 and end with the
//! statement's transaction, `jit` and `enable_nestloop` stay `on`, and peek
//! statements keep `max_parallel_workers_per_gather = 0`.

use super::*;
use testcontainers::ImageExt;
use testcontainers::runners::AsyncRunner;
use testcontainers_modules::postgres::Postgres;
use tokio_postgres::NoTls;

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

async fn show(client: &tokio_postgres::Client, setting: &str) -> String {
    client
        .query_one(&format!("SHOW {setting}"), &[])
        .await
        .expect("SHOW")
        .get(0)
}

/// `enable_nestloop`, `jit`, `jit_*_above_cost`, and
/// `max_parallel_workers_per_gather` as the statement sees them, through
/// `execute`.
async fn settings_seen_by_the_statement(
    client: &mut tokio_postgres::Client,
    with_deadline: bool,
    disable_parallel: bool,
) -> Vec<Option<Value>> {
    let tx = client
        .build_transaction()
        .read_only(true)
        .start()
        .await
        .expect("begin");
    apply_jit_guard(&tx).await.expect("jit guard");
    let timeout = Duration::from_secs(30);
    let deadline = with_deadline.then(|| Instant::now() + timeout);
    let result = match execute(
        &tx,
        "SELECT current_setting('enable_nestloop') AS nestloop, \
         current_setting('jit') AS jit, \
         current_setting('jit_above_cost')::double precision::bigint::text AS jit_above, \
         current_setting('jit_inline_above_cost')::double precision::bigint::text AS jit_inline, \
         current_setting('jit_optimize_above_cost')::double precision::bigint::text AS jit_optimize, \
         current_setting('max_parallel_workers_per_gather') AS parallel",
        Vec::new(),
        10,
        timeout,
        deadline,
        disable_parallel,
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

async fn assert_jit_guard_behavior(tag: &str) {
    let (_container, mut client) = start_pg(tag).await;
    assert_eq!(show(&client, "enable_nestloop").await, "on");
    assert_eq!(show(&client, "jit").await, "on");
    let default_jit_above = show(&client, "jit_above_cost").await;
    let default_jit_inline = show(&client, "jit_inline_above_cost").await;
    let default_jit_optimize = show(&client, "jit_optimize_above_cost").await;
    let default_parallel = show(&client, "max_parallel_workers_per_gather").await;

    // Non-peek without explicit deadline: JIT thresholds rise to 50M together;
    // jit, enable_nestloop, and parallel workers stay at defaults.
    let seen = settings_seen_by_the_statement(&mut client, false, false).await;
    assert_eq!(
        seen,
        vec![
            text("on"),
            text("on"),
            text("50000000"),
            text("50000000"),
            text("50000000"),
            text(&default_parallel),
        ],
        "PG {tag}: non-peek settings"
    );

    // Non-peek with a monotonic deadline (prefilter path): parallel workers stay at defaults.
    let seen_deadline = settings_seen_by_the_statement(&mut client, true, false).await;
    assert_eq!(
        seen_deadline,
        vec![
            text("on"),
            text("on"),
            text("50000000"),
            text("50000000"),
            text("50000000"),
            text(&default_parallel),
        ],
        "PG {tag}: non-peek monotonic-deadline settings"
    );

    // Peek: JIT thresholds rise to 50M, max_parallel_workers_per_gather goes to 0, enable_nestloop stays on.
    let seen_peek = settings_seen_by_the_statement(&mut client, true, true).await;
    assert_eq!(
        seen_peek,
        vec![
            text("on"),
            text("on"),
            text("50000000"),
            text("50000000"),
            text("50000000"),
            text("0"),
        ],
        "PG {tag}: peek settings"
    );

    // The connection keeps its own settings after the transaction ends.
    assert_eq!(show(&client, "enable_nestloop").await, "on");
    assert_eq!(show(&client, "jit").await, "on");
    assert_eq!(show(&client, "jit_above_cost").await, default_jit_above);
    assert_eq!(
        show(&client, "jit_inline_above_cost").await,
        default_jit_inline
    );
    assert_eq!(
        show(&client, "jit_optimize_above_cost").await,
        default_jit_optimize
    );
    assert_eq!(
        show(&client, "max_parallel_workers_per_gather").await,
        default_parallel
    );
}

#[tokio::test]
async fn jit_guard_holds_for_statement_and_leaves_nestloop_on_pg16() {
    assert_jit_guard_behavior("16-alpine").await;
}

#[tokio::test]
async fn jit_guard_holds_for_statement_and_leaves_nestloop_on_pg18() {
    assert_jit_guard_behavior("18-alpine").await;
}

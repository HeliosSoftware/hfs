//! Cancellation of blocking SQLite work that belongs to a request.
//!
//! A request runs its database work on a blocking thread, which keeps going
//! when the future of the request is dropped (the request timeout of the
//! server, or a client that went away). [`request_blocking`] marks the
//! blocking thread with a flag that is raised when the awaiting future is
//! dropped (see [`crate::backends::request_scope`]), and every pooled
//! connection carries a progress handler ([`install`]) that interrupts the
//! running statement once the flag of the thread it runs on is raised. The
//! statement fails with `SQLITE_INTERRUPT`, the closure returns, and its
//! connection goes back to the pool. Loops that match rows already read,
//! such as a `regex` filter, look at the flag with [`check`] on every row.
//!
//! Work that is not started through [`request_blocking`] (startup, imports,
//! background threads) has no flag and is never interrupted.
//!
//! An abandoned closure keeps running until it meets an interrupted statement
//! and returns the error. Some helpers read a failed statement as "no row",
//! so what such a closure computes cannot be trusted: the shared caches store
//! nothing while [`cancelled`] holds, and the cache fills that are shielded
//! once running are not started ([`check`]). The flag is only ever raised, so
//! testing it at the time of the write covers everything computed before.

use rusqlite::Connection;

#[cfg(test)]
pub(crate) use crate::backends::request_scope::{abandoned_for_test, awaited_for_test};
pub(crate) use crate::backends::request_scope::{cancelled, check, request_blocking, shield};

/// Virtual-machine instructions SQLite runs between two looks at the flag.
const PROGRESS_OPS: i32 = 1000;

/// Registers the progress handler that interrupts a statement when the
/// request of the thread running it has been dropped.
pub(crate) fn install(conn: &mut Connection) -> rusqlite::Result<()> {
    conn.progress_handler(PROGRESS_OPS, Some(cancelled))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::sqlite::SqliteTerminologyBackend;
    use crate::error::HtsError;
    use rusqlite::ErrorCode;
    use std::time::Duration;

    /// Counts to `limit` one row at a time: far more than [`PROGRESS_OPS`]
    /// instructions, and bounded so a failing test still ends.
    fn count_to(conn: &Connection, limit: i64) -> rusqlite::Result<i64> {
        conn.query_row(
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < ?1) \
             SELECT count(*) FROM n",
            [limit],
            |row| row.get(0),
        )
    }

    fn backend() -> SqliteTerminologyBackend {
        SqliteTerminologyBackend::in_memory().expect("in-memory backend should initialise")
    }

    #[tokio::test]
    async fn dropping_the_request_interrupts_its_statement_and_frees_the_connection() {
        let backend = backend();
        let pool = backend.pool().clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel();

        let mut request = Box::pin(request_blocking(move || {
            let conn = pool.get().expect("pooled connection");
            let _ = started_tx.send(());
            let outcome = count_to(&conn, 100_000_000);
            drop(conn);
            let _ = done_tx.send(outcome.map_err(|e| e.sqlite_error_code()));
        }));

        tokio::select! {
            _ = &mut request => panic!("the statement should still be running"),
            started = started_rx => started.expect("the work should have started"),
        }
        drop(request);

        let outcome =
            tokio::task::spawn_blocking(move || done_rx.recv_timeout(Duration::from_secs(60)))
                .await
                .expect("join")
                .expect("the abandoned work should report back");
        assert_eq!(outcome, Err(Some(ErrorCode::OperationInterrupted)));

        let state = backend.pool().state();
        assert_eq!(state.idle_connections, state.connections);
    }

    #[tokio::test]
    async fn a_request_that_is_awaited_runs_to_completion() {
        let backend = backend();
        let pool = backend.pool().clone();
        let counted = request_blocking(move || {
            let conn = pool.get().expect("pooled connection");
            count_to(&conn, 200_000)
        })
        .await
        .expect("join")
        .expect("query");
        assert_eq!(counted, 200_000);
    }

    #[test]
    fn a_raised_flag_interrupts_statements_only_while_unshielded() {
        let backend = backend();
        let conn = backend.pool().get().expect("pooled connection");

        assert_eq!(count_to(&conn, 200_000).expect("no flag"), 200_000);

        let scope = abandoned_for_test();
        assert!(cancelled());
        assert!(matches!(check(), Err(HtsError::TooCostly(_))));
        assert_eq!(
            count_to(&conn, 200_000).map_err(|e| e.sqlite_error_code()),
            Err(Some(ErrorCode::OperationInterrupted))
        );

        {
            let _shield = shield();
            assert!(!cancelled());
            assert!(check().is_ok());
            assert_eq!(count_to(&conn, 200_000).expect("shielded"), 200_000);
        }
        assert!(cancelled());

        drop(scope);
        assert!(!cancelled());
        assert_eq!(count_to(&conn, 200_000).expect("scope ended"), 200_000);
    }

    #[test]
    fn a_transaction_can_be_rolled_back_after_an_interrupt() {
        let backend = backend();
        let conn = backend.pool().get().expect("pooled connection");
        let _scope = abandoned_for_test();

        conn.execute_batch("BEGIN IMMEDIATE").expect("begin");
        assert!(count_to(&conn, 200_000).is_err());
        conn.execute_batch("ROLLBACK").expect("rollback");
        assert!(conn.is_autocommit());
    }
}

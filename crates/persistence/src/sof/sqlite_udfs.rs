//! SQLite scalar UDFs registered for the in-DB SOF runner.
//!
//! These functions cover SQL operations that the SoF v2 conformance suite
//! exercises but that don't have a clean built-in equivalent in SQLite's JSON1
//! /core dialect (no regex, no `split_part`, no `last_value`-of-string). The
//! UDFs are registered on every pooled connection at acquire time via the
//! `SqliteConnectionManager::with_init` callback wired in
//! `backends::sqlite::backend`.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use helios_sof::{MAX_REPEAT_DEPTH, MAX_REPEAT_NODES};
use rusqlite::Connection;
use rusqlite::functions::{Context, FunctionFlags};
use rusqlite::types::ValueRef;

use super::emit::{REPEAT_LIMIT_MARKER, repeat_depth_message, repeat_nodes_message};

/// Rows each `repeat` traversal of one running statement has produced, by a
/// hash of the traversal's CTE alias, resource id and scope key.
#[derive(Default)]
struct RepeatCounts(Mutex<HashMap<u64, usize>>);

/// Registers the SOF helper UDFs on `conn`.
///
/// Currently:
/// - `fhir_last_segment(text) -> text` — substring of the input after the
///   last `/`, used by `getReferenceKey()` to extract the id portion of a
///   `Reference.reference` like `Patient/123`. Returns the input unchanged
///   when no `/` is present, and NULL when the input is NULL.
/// - `sof_repeat_guard(cte, rid, pkey, parent_depth) -> integer` — called
///   once for every row a recursive `repeat` CTE produces. Returns the row's
///   level, `parent_depth + 1`. Fails the statement when that level reaches
///   [`MAX_REPEAT_DEPTH`], or when the traversal `(cte, rid, pkey)` has
///   produced more than [`MAX_REPEAT_NODES`] rows in the running statement.
///   `cte` must be a literal: the counts of a statement hang off it and are
///   dropped when the statement ends.
pub fn register(conn: &Connection) -> rusqlite::Result<()> {
    conn.create_scalar_function(
        "fhir_last_segment",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let arg = ctx.get_raw(0);
            let s = match arg {
                rusqlite::types::ValueRef::Null => return Ok(None::<String>),
                rusqlite::types::ValueRef::Text(t) => std::str::from_utf8(t)
                    .map_err(|e| rusqlite::Error::UserFunctionError(Box::new(e)))?,
                _ => {
                    return Err(rusqlite::Error::UserFunctionError(
                        "fhir_last_segment expects a text argument".into(),
                    ));
                }
            };
            Ok(Some(match s.rfind('/') {
                Some(idx) => s[idx + 1..].to_string(),
                None => s.to_string(),
            }))
        },
    )?;

    let running: Mutex<Weak<RepeatCounts>> = Mutex::new(Weak::new());
    conn.create_scalar_function(
        "sof_repeat_guard",
        4,
        FunctionFlags::SQLITE_UTF8,
        move |ctx| repeat_guard(ctx, &running),
    )?;
    Ok(())
}

fn repeat_limit_error(message: String) -> rusqlite::Error {
    rusqlite::Error::UserFunctionError(format!("{REPEAT_LIMIT_MARKER}{message}").into())
}

fn repeat_guard(ctx: &Context<'_>, running: &Mutex<Weak<RepeatCounts>>) -> rusqlite::Result<i64> {
    let level = ctx.get::<i64>(3)?.saturating_add(1);
    if usize::try_from(level).is_ok_and(|level| level >= MAX_REPEAT_DEPTH) {
        return Err(repeat_limit_error(repeat_depth_message()));
    }

    let mut hasher = DefaultHasher::new();
    for arg in 0..3 {
        match ctx.get_raw(arg) {
            ValueRef::Null => 0u8.hash(&mut hasher),
            ValueRef::Integer(n) => n.hash(&mut hasher),
            ValueRef::Real(f) => f.to_bits().hash(&mut hasher),
            ValueRef::Text(bytes) | ValueRef::Blob(bytes) => bytes.hash(&mut hasher),
        }
    }
    let traversal = hasher.finish();

    let statement = statement_counts(ctx, running)?;
    let mut counts = statement.0.lock().unwrap_or_else(PoisonError::into_inner);
    let produced = counts.entry(traversal).or_insert(0);
    *produced += 1;
    if *produced > MAX_REPEAT_NODES {
        return Err(repeat_limit_error(repeat_nodes_message()));
    }
    Ok(level)
}

/// The counts of the statement this call belongs to.
///
/// Each call site keeps a handle to them as the auxiliary data of its literal
/// first argument, which SQLite drops when the statement ends. `running`
/// points at the same counts without keeping them alive: a call site without
/// a handle joins them while another call site of the statement still holds
/// one, and starts empty counts otherwise, which is the first call of a new
/// statement.
fn statement_counts(
    ctx: &Context<'_>,
    running: &Mutex<Weak<RepeatCounts>>,
) -> rusqlite::Result<Arc<RepeatCounts>> {
    if let Some(held) = ctx.get_aux::<Arc<RepeatCounts>>(0)? {
        return Ok(Arc::clone(held.as_ref()));
    }
    let mut running = running.lock().unwrap_or_else(PoisonError::into_inner);
    let counts = match running.upgrade() {
        Some(counts) => counts,
        None => {
            let fresh = Arc::new(RepeatCounts::default());
            *running = Arc::downgrade(&fresh);
            fresh
        }
    };
    ctx.set_aux(0, Arc::clone(&counts))?;
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> Connection {
        let conn = Connection::open_in_memory().expect("open");
        register(&conn).expect("register");
        conn
    }

    /// `n` rows, each passed through the guard as a row of traversal `rid`.
    fn guarded_rows(rid: &str, n: usize) -> String {
        format!(
            "SELECT sof_repeat_guard('rec_0', '{rid}', '', 0) AS depth FROM (\
             WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < {n}) \
             SELECT x FROM c)"
        )
    }

    fn run(conn: &Connection, sql: &str) -> Result<usize, String> {
        let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;
        let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
        let mut count = 0;
        loop {
            match rows.next() {
                Ok(Some(_)) => count += 1,
                Ok(None) => return Ok(count),
                Err(e) => return Err(e.to_string()),
            }
        }
    }

    #[test]
    fn the_guard_returns_the_level_below_its_parent() {
        let conn = conn();
        let level: i64 = conn
            .query_row("SELECT sof_repeat_guard('rec_0', 'a', '', 4)", [], |row| {
                row.get(0)
            })
            .expect("level");
        assert_eq!(level, 5);
    }

    #[test]
    fn a_level_at_the_depth_limit_is_refused() {
        let conn = conn();
        let deepest = MAX_REPEAT_DEPTH - 2;
        assert_eq!(
            run(
                &conn,
                &format!("SELECT sof_repeat_guard('rec_0', 'a', '', {deepest})")
            ),
            Ok(1)
        );
        let err = run(
            &conn,
            &format!("SELECT sof_repeat_guard('rec_0', 'a', '', {})", deepest + 1),
        )
        .expect_err("a node at the limit is refused");
        assert!(
            err.contains(&format!("{REPEAT_LIMIT_MARKER}{}", repeat_depth_message())),
            "{err}"
        );
    }

    #[test]
    fn a_traversal_past_the_node_limit_is_refused() {
        let conn = conn();
        assert_eq!(
            run(&conn, &guarded_rows("a", MAX_REPEAT_NODES)),
            Ok(MAX_REPEAT_NODES)
        );
        let err = run(&conn, &guarded_rows("a", MAX_REPEAT_NODES + 1))
            .expect_err("one node too many is refused");
        assert!(
            err.contains(&format!("{REPEAT_LIMIT_MARKER}{}", repeat_nodes_message())),
            "{err}"
        );
    }

    /// The counts belong to one statement: a traversal that stays under the
    /// limit is accepted again and again on the same connection.
    #[test]
    fn counts_do_not_carry_over_to_the_next_statement() {
        let conn = conn();
        for _ in 0..3 {
            assert_eq!(
                run(&conn, &guarded_rows("a", MAX_REPEAT_NODES)),
                Ok(MAX_REPEAT_NODES)
            );
        }
        assert!(run(&conn, &guarded_rows("a", MAX_REPEAT_NODES + 1)).is_err());
        assert_eq!(
            run(&conn, &guarded_rows("a", MAX_REPEAT_NODES)),
            Ok(MAX_REPEAT_NODES)
        );
    }

    /// The seed and step branches of one CTE are separate call sites and
    /// count into the same traversal; another resource has its own count.
    #[test]
    fn call_sites_of_a_statement_share_the_count_of_a_traversal() {
        let conn = conn();
        let half = MAX_REPEAT_NODES / 2;
        let two_sites = |first: &str, second: &str, extra: usize| {
            format!(
                "{} UNION ALL {}",
                guarded_rows(first, half),
                guarded_rows(second, MAX_REPEAT_NODES - half + extra)
            )
        };
        assert_eq!(run(&conn, &two_sites("a", "a", 0)), Ok(MAX_REPEAT_NODES));
        assert!(run(&conn, &two_sites("a", "a", 1)).is_err());
        assert_eq!(
            run(&conn, &two_sites("a", "b", 1)),
            Ok(MAX_REPEAT_NODES + 1)
        );
    }
}

//! Embedded SQLite engine for SQL Queries on storage backends that have no
//! SQL engine of their own (MongoDB, S3).
//!
//! One in-memory database per request. Each depends-on ViewDefinition is
//! materialized into a named table; the user's SQL then runs against those
//! tables. SQLite and PostgreSQL backends do not use it: they run the query
//! inside the primary database (see [`super::native`], #2902).

use futures::Stream;
use futures::StreamExt;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::limits::Limit;
use rusqlite::{Connection, ToSql, params_from_iter};
use serde_json::Value;
use std::collections::HashSet;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use super::native::sqlite_function_allowed;
use super::{BoundParam, SqlQueryError};
use crate::SofError;
use crate::column_types::{AnsiType, ColumnTypeInfo, default_for_fhir_type, resolve_columns};

/// FHIR type code for a column. Mirrors the value-set used by
/// `ViewDefinition.select.column.type` so we can pick the correct value[X]
/// when rendering `_format=fhir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColumnFhirType {
    Boolean,
    Integer,
    Integer64,
    Decimal,
    Date,
    DateTime,
    Instant,
    Time,
    Base64Binary,
    /// Catch-all for `string`, `code`, `id`, `uri`, `canonical`, `url`,
    /// `markdown`, `oid`, etc. The exact code is preserved so the FHIR
    /// formatter can emit `valueCode` vs `valueString` correctly.
    String(String),
}

impl ColumnFhirType {
    pub fn from_code(code: &str) -> Self {
        match code {
            "boolean" => ColumnFhirType::Boolean,
            "integer" | "positiveInt" | "unsignedInt" => ColumnFhirType::Integer,
            "integer64" => ColumnFhirType::Integer64,
            "decimal" => ColumnFhirType::Decimal,
            "date" => ColumnFhirType::Date,
            "dateTime" => ColumnFhirType::DateTime,
            "instant" => ColumnFhirType::Instant,
            "time" => ColumnFhirType::Time,
            "base64Binary" => ColumnFhirType::Base64Binary,
            other => ColumnFhirType::String(other.to_string()),
        }
    }

    /// The canonical FHIR type code for this type (#842/04): the
    /// representative code [`Self::from_code`] maps every original code in
    /// this variant's family to (`"integer"` for `integer`, `positiveInt`,
    /// and `unsignedInt` alike), except [`ColumnFhirType::String`], which
    /// returns the exact code it was built from. Used to display a
    /// resolved dependency's own declared column type (the SQL Library
    /// Columns card's *Type* cell, #842) without re-deriving it from the
    /// source `ViewDefinition` JSON a second time.
    pub fn code(&self) -> &str {
        match self {
            ColumnFhirType::Boolean => "boolean",
            ColumnFhirType::Integer => "integer",
            ColumnFhirType::Integer64 => "integer64",
            ColumnFhirType::Decimal => "decimal",
            ColumnFhirType::Date => "date",
            ColumnFhirType::DateTime => "dateTime",
            ColumnFhirType::Instant => "instant",
            ColumnFhirType::Time => "time",
            ColumnFhirType::Base64Binary => "base64Binary",
            ColumnFhirType::String(code) => code,
        }
    }

    /// The type this column is stored and rendered as once an `ansi/type` tag
    /// has overridden the default for `self` (the declared FHIR type). The tag
    /// was already checked for compatibility, so every arm is a refinement of
    /// the declared type; a declared type that already satisfies the tag is
    /// kept so `_format=fhir` still picks its exact `value[x]`.
    pub fn with_ansi_override(self, ansi: AnsiType) -> Self {
        match (ansi, self) {
            (AnsiType::Varchar, ColumnFhirType::String(code)) => ColumnFhirType::String(code),
            (AnsiType::Varchar, _) => ColumnFhirType::String("string".to_string()),
            (AnsiType::Boolean, _) => ColumnFhirType::Boolean,
            (AnsiType::Int, _) => ColumnFhirType::Integer,
            (AnsiType::BigInt, _) => ColumnFhirType::Integer64,
            (AnsiType::Double, _) => ColumnFhirType::Decimal,
            (AnsiType::Date, _) => ColumnFhirType::Date,
            (AnsiType::Time, _) => ColumnFhirType::Time,
            (AnsiType::Timestamp | AnsiType::TimestampTz, ColumnFhirType::Instant) => {
                ColumnFhirType::Instant
            }
            (AnsiType::Timestamp | AnsiType::TimestampTz, _) => ColumnFhirType::DateTime,
            (AnsiType::Binary, _) => ColumnFhirType::Base64Binary,
        }
    }

    /// SQLite type-affinity declaration for `CREATE TABLE`.
    pub fn sqlite_affinity(&self) -> &'static str {
        match self {
            ColumnFhirType::Boolean | ColumnFhirType::Integer | ColumnFhirType::Integer64 => {
                "INTEGER"
            }
            ColumnFhirType::Decimal => "REAL",
            _ => "TEXT",
        }
    }
}

/// One column in a materialized table.
#[derive(Debug, Clone)]
pub struct ColumnSchema {
    pub name: String,
    pub fhir_type: ColumnFhirType,
    /// The resolved ISO/IEC 9075 type (the `ansi/type` tag if the column has
    /// one, else the default for its declared `type`), when it is known. It is
    /// kept beside `fhir_type` because a tag override is not recoverable from
    /// the post-override `fhir_type` (a `DATE` tag and a declared `date` both
    /// end up as [`ColumnFhirType::Date`]).
    pub ansi: Option<AnsiType>,
}

/// Per-table schema: the column list (order matters for INSERT).
#[derive(Debug, Clone)]
pub struct TableSchema {
    pub columns: Vec<ColumnSchema>,
}

impl TableSchema {
    /// Build a schema from a ViewDefinition's `select[].column[]` list.
    /// Walks every `select` entry (including nested `select` under `forEach`)
    /// and keeps the first declaration of each column name. In particular,
    /// unionAll branches contribute rows to the same columns, not new columns.
    ///
    /// Infallible: if a column carries an invalid `ansi/type` tag the tag is
    /// ignored here and the declared `type` is used. Callers that must reject
    /// such a ViewDefinition use [`Self::try_from_view_definition`].
    pub fn from_view_definition(view: &Value) -> Self {
        Self::try_from_view_definition(view).unwrap_or_else(|_| {
            let mut columns = Vec::new();
            if let Some(selects) = view.get("select").and_then(|v| v.as_array()) {
                for s in selects {
                    collect_columns(s, &mut columns);
                }
            }
            let mut seen = HashSet::new();
            columns.retain(|column| seen.insert(column.name.clone()));
            TableSchema { columns }
        })
    }

    /// Like [`Self::from_view_definition`], but honours the `ansi/type` column
    /// tag (resolved through [`crate::column_types::resolve_columns`]) and
    /// returns [`SofError::InvalidViewDefinition`] for an unknown or
    /// incompatible tag value.
    pub fn try_from_view_definition(view: &Value) -> Result<Self, SofError> {
        let columns = resolve_columns(view)?
            .into_iter()
            .map(|info| {
                let declared =
                    ColumnFhirType::from_code(info.fhir_type.as_deref().unwrap_or("string"));
                let fhir_type = match (info.overridden, info.ansi) {
                    (true, Some(ansi)) => declared.with_ansi_override(ansi),
                    _ => declared,
                };
                ColumnSchema {
                    name: info.name,
                    fhir_type,
                    ansi: info.ansi,
                }
            })
            .collect();
        Ok(TableSchema { columns })
    }
}

fn collect_columns(select: &Value, out: &mut Vec<ColumnSchema>) {
    if let Some(cols) = select.get("column").and_then(|v| v.as_array()) {
        for col in cols {
            let Some(name) = col.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let type_code = col
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("string")
                .to_string();
            out.push(ColumnSchema {
                name: name.to_string(),
                fhir_type: ColumnFhirType::from_code(&type_code),
                ansi: Some(default_for_fhir_type(&type_code)),
            });
        }
    }
    if let Some(nested) = select.get("select").and_then(|v| v.as_array()) {
        for s in nested {
            collect_columns(s, out);
        }
    }
    if let Some(union) = select.get("unionAll").and_then(|v| v.as_array()) {
        for s in union {
            collect_columns(s, out);
        }
    }
}

/// One column as declared by a ViewDefinition, before any defaulting.
///
/// Unlike [`ColumnSchema`], a column without a `type` keeps `fhir_type: None`
/// (so a columnar writer can fall back to inferring from the data) and the
/// `collection` flag is preserved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredColumn {
    /// Column name.
    pub name: String,
    /// The declared FHIR `type`, or `None` to infer it from the data.
    pub fhir_type: Option<ColumnFhirType>,
    /// Whether the column is declared `collection: true`.
    pub collection: bool,
    /// The resolved ISO/IEC 9075 type: the `ansi/type` tag if the column has
    /// one, else the default mapping for `fhir_type`. `None` when the column
    /// declares neither (its type is inferred from the data).
    pub ansi: Option<AnsiType>,
}

impl From<&ColumnTypeInfo> for DeclaredColumn {
    fn from(info: &ColumnTypeInfo) -> Self {
        DeclaredColumn {
            name: info.name.clone(),
            fhir_type: info.fhir_type.as_deref().map(ColumnFhirType::from_code),
            collection: info.collection,
            ansi: info.ansi,
        }
    }
}

/// Declared columns for a query result: each column takes the type the query
/// reported, so every consumer (`$sql-run`, exports) builds the same schema.
pub fn declared_from_query_types(
    columns: &[String],
    types: &[ColumnFhirType],
) -> Vec<DeclaredColumn> {
    columns
        .iter()
        .zip(types)
        .map(|(name, t)| DeclaredColumn {
            name: name.clone(),
            fhir_type: Some(t.clone()),
            collection: false,
            ansi: Some(default_for_fhir_type(t.code())),
        })
        .collect()
}

/// Declared columns of a ViewDefinition, in declaration order, keeping the
/// first declaration of each name (same walk as [`TableSchema::from_view_definition`]).
///
/// Infallible: if a column carries an invalid `ansi/type` tag, every column
/// falls back to the default mapping for its declared `type` and the tag is
/// ignored. Callers that must reject such a ViewDefinition use
/// [`try_declared_columns`].
pub fn declared_columns(view: &Value) -> Vec<DeclaredColumn> {
    try_declared_columns(view).unwrap_or_else(|_| untagged_declared_columns(view))
}

/// Declared columns of a ViewDefinition with each column's resolved SQL type
/// (the declared `type`'s default mapping, or its `ansi/type` tag). Fails with
/// [`SofError::InvalidViewDefinition`], naming the column, when a tag is
/// unknown, not a string, or incompatible with the column's `type`.
pub fn try_declared_columns(view: &Value) -> Result<Vec<DeclaredColumn>, SofError> {
    Ok(resolve_columns(view)?
        .iter()
        .map(DeclaredColumn::from)
        .collect())
}

fn untagged_declared_columns(view: &Value) -> Vec<DeclaredColumn> {
    fn walk(select: &Value, out: &mut Vec<DeclaredColumn>) {
        if let Some(cols) = select.get("column").and_then(|v| v.as_array()) {
            for col in cols {
                let Some(name) = col.get("name").and_then(|v| v.as_str()) else {
                    continue;
                };
                let fhir_type = col
                    .get("type")
                    .and_then(|v| v.as_str())
                    .map(ColumnFhirType::from_code);
                out.push(DeclaredColumn {
                    name: name.to_string(),
                    ansi: fhir_type.as_ref().map(|t| default_for_fhir_type(t.code())),
                    fhir_type,
                    collection: col
                        .get("collection")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                });
            }
        }
        for key in ["select", "unionAll"] {
            if let Some(nested) = select.get(key).and_then(|v| v.as_array()) {
                for s in nested {
                    walk(s, out);
                }
            }
        }
    }

    let mut columns = Vec::new();
    if let Some(selects) = view.get("select").and_then(|v| v.as_array()) {
        for s in selects {
            walk(s, &mut columns);
        }
    }
    let mut seen = HashSet::new();
    columns.retain(|column| seen.insert(column.name.clone()));
    columns
}

/// Result of running the user query.
pub struct QueryResult {
    pub columns: Vec<String>,
    /// Column FHIR types, in `columns` order. Inferred from the rusqlite
    /// declared column type plus a per-row check (NULL columns fall back to
    /// `String`).
    pub column_types: Vec<ColumnFhirType>,
    /// Each row is a Vec of optional values in `columns` order.
    pub rows: Vec<Vec<Option<Value>>>,
}

/// Largest string, BLOB or row, in bytes, that a SQLite connection running a
/// SQL Query may build or read (`SQLITE_LIMIT_LENGTH`). SQLite's own default
/// is 1,000,000,000. A statement that passes it fails with SQLite's "string
/// or blob too big" error instead of allocating the value.
///
/// It is the first entry of [`CALLER_SQL_LIMITS`], the SQLite run-time limits
/// that bound one statement of caller SQL (#3512). The limits of that kind
/// which are not in the list keep SQLite's default, for these reasons:
///
/// - `SQLITE_LIMIT_COLUMN` (2,000): nothing bounds how many columns a
///   ViewDefinition declares, and a view is one relation of the statement on
///   the primary database and one table of the embedded engine, so a lower
///   value would refuse a query over a view the row runners accept. What a
///   wide result costs is bounded by the row limit and by
///   [`MAX_SQL_VALUE_BYTES`].
/// - `SQLITE_LIMIT_FUNCTION_ARG` (1,000): an argument list costs what its
///   text costs, which [`MAX_SQL_STATEMENT_BYTES`] bounds, and a
///   `json_object` over a wide view takes two arguments per column.
/// - `SQLITE_LIMIT_VARIABLE_NUMBER` (32,766): the statement composed for the
///   primary database binds one slot per constant a ViewDefinition uses, a
///   number nothing bounds, and what a statement can make SQLite allocate
///   by naming the highest slot is one empty value per slot (about 2 MB at
///   the default).
/// - `SQLITE_LIMIT_EXPR_DEPTH` (1,000): it also bounds how deep subqueries
///   and views nest, and the statement composed for the primary database
///   needs 319 of it for 16 views (`HFS_SOF_SQLQUERY_MAX_VDS` at its
///   default) of 64 columns each, as `measure_the_widest_plan` in
///   `helios-persistence` (`sof::sqlite_native`) prints. A value with a
///   margin over that is no lower than the default.
pub const MAX_SQL_VALUE_BYTES: i32 = 128 * 1024 * 1024;

/// SQLite virtual-machine steps between two checks of the embedded engine's
/// persistent cancellation flag.
const PROGRESS_STEPS: i32 = 10_000;

/// Longest statement, in bytes, that a SQLite connection running a SQL Query
/// may prepare (`SQLITE_LIMIT_SQL_LENGTH`). SQLite's own default is
/// 1,000,000,000. The parse tree of a statement is many times its text, so
/// this is what bounds the memory one statement takes before it runs.
///
/// On the primary database the statement is the one HFS composes: the
/// Library's SQL after the compiled SQL of every ViewDefinition and SQL View
/// it reaches. A compiled column is a few hundred bytes; the widest-plan test
/// of `helios-persistence` (`sof::sqlite_native`) composes 16 views
/// (`HFS_SOF_SQLQUERY_MAX_VDS` at its default) of 64 columns each and requires
/// the statement to fit four times. A deployment that raises
/// `HFS_SOF_SQLQUERY_MAX_VDS` has the same 8 MiB for more views. A longer
/// statement fails with SQLite's "statement too long" error.
pub const MAX_SQL_STATEMENT_BYTES: i32 = 8 * 1024 * 1024;

/// Longest `LIKE` or `GLOB` pattern, in bytes, a SQL Query statement may
/// match with (`SQLITE_LIMIT_LIKE_PATTERN_LENGTH`). SQLite's own default is
/// 50,000. Matching costs up to the pattern length times the text length for
/// every row, and the pattern can be a bound parameter or a column value.
///
/// The only patterns in compiled view SQL are `'<Type>/%'` and
/// `'%/<Type>/%'` for `getReferenceKey(<Type>)`. A longer pattern fails the
/// statement with SQLite's "LIKE or GLOB pattern too complex" error.
pub const MAX_SQL_LIKE_PATTERN_BYTES: i32 = 1024;

/// Most `SELECT`s one compound `SELECT` (`UNION`, `UNION ALL`, `INTERSECT`,
/// `EXCEPT`) of a SQL Query statement may join
/// (`SQLITE_LIMIT_COMPOUND_SELECT`). SQLite's own default is 500. SQLite
/// generates code for a compound recursively, one level per term.
///
/// It is twice the 64 branches a `unionAll` ViewDefinition can compile to,
/// the largest compound HFS writes itself; each view is a compound of its
/// own, so the number of views does not add up. A longer compound fails with
/// SQLite's "too many terms in compound SELECT" error.
pub const MAX_SQL_COMPOUND_SELECT_TERMS: i32 = 128;

/// Most bytes the rows read from one SQL Query statement may hold (#3768).
/// [`MAX_SQL_VALUE_BYTES`] bounds one value; this bounds what every row and
/// column of the result takes once buffered whole in [`QueryResult`]. Every
/// cell counts the [`BUFFERED_CELL_BYTES`] it occupies there, a NULL and a
/// number included; text adds its bytes and a BLOB the bytes of its base64
/// form.
///
/// It is twice [`MAX_SQL_VALUE_BYTES`], so one value at that cap still fits,
/// and about 2,700 bytes a row at the default `HFS_SOF_SQLQUERY_MAX_ROWS`
/// (100,000), which is 37 cells of NULLs or numbers: about 3.7 million
/// cells in all. A value is counted before it is copied out of SQLite, so a
/// result past the budget fails with [`SqlQueryError::ResultTooLarge`]
/// without the value that passed it being read.
///
/// It is not one of [`CALLER_SQL_LIMITS`]: SQLite has no per-connection
/// memory limit, so what a statement holds inside SQLite while it runs (a
/// sort, a materialised subquery) is bounded only by the row and time limits.
pub const MAX_SQL_RESULT_BYTES: usize = 256 * 1024 * 1024;

const CALLER_SQL_LIMIT_COUNT: usize = 4;

/// The SQLite run-time limits a connection has while it runs caller SQL, with
/// their values. The embedded engine and the primary SQLite database both
/// apply this list, through [`SavedSqlLimits`].
pub const CALLER_SQL_LIMITS: [(Limit, i32); CALLER_SQL_LIMIT_COUNT] = [
    (Limit::SQLITE_LIMIT_LENGTH, MAX_SQL_VALUE_BYTES),
    (Limit::SQLITE_LIMIT_SQL_LENGTH, MAX_SQL_STATEMENT_BYTES),
    (
        Limit::SQLITE_LIMIT_LIKE_PATTERN_LENGTH,
        MAX_SQL_LIKE_PATTERN_BYTES,
    ),
    (
        Limit::SQLITE_LIMIT_COMPOUND_SELECT,
        MAX_SQL_COMPOUND_SELECT_TERMS,
    ),
];

/// The values a connection had for the limits of [`CALLER_SQL_LIMITS`] before
/// [`SavedSqlLimits::lower`] replaced them, in the order of that list.
#[derive(Debug, Clone, Copy)]
pub struct SavedSqlLimits([i32; CALLER_SQL_LIMIT_COUNT]);

impl SavedSqlLimits {
    /// Lowers every limit of [`CALLER_SQL_LIMITS`] on `conn` and returns the
    /// values to give back to [`Self::restore`] once the caller's statement
    /// is done. A limit the connection already holds below the listed value
    /// is kept. On an error the connection is left as it was.
    pub fn lower(conn: &Connection) -> rusqlite::Result<Self> {
        let mut values = [0; CALLER_SQL_LIMIT_COUNT];
        for (value, (limit, _)) in values.iter_mut().zip(CALLER_SQL_LIMITS) {
            *value = conn.limit(limit)?;
        }
        let saved = Self(values);
        for (current, (limit, lowered)) in values.into_iter().zip(CALLER_SQL_LIMITS) {
            if let Err(e) = conn.set_limit(limit, lowered.min(current)) {
                saved.restore(conn);
                return Err(e);
            }
        }
        Ok(saved)
    }

    /// Puts the saved values back on `conn`.
    pub fn restore(&self, conn: &Connection) {
        for (value, (limit, _)) in self.0.into_iter().zip(CALLER_SQL_LIMITS) {
            let _ = conn.set_limit(limit, value);
        }
    }
}

/// The in-memory SQLite engine.
pub struct InMemorySqlEngine {
    conn: Connection,
    /// Persistent cancellation flag checked at blocking-worker start, before
    /// each statement/insert row, and from the SQLite progress handler so
    /// queued or idle work stops immediately when a caller times out or drops.
    cancelled: Arc<AtomicBool>,
}

impl InMemorySqlEngine {
    pub fn open() -> Result<Self, SqlQueryError> {
        let conn = Connection::open_in_memory()?;
        // Aggressive in-memory pragmas — we never persist this DB.
        conn.execute_batch(
            "PRAGMA journal_mode = MEMORY;
             PRAGMA synchronous = OFF;
             PRAGMA temp_store = MEMORY;
             PRAGMA foreign_keys = OFF;",
        )?;
        conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, MAX_SQL_VALUE_BYTES)?;
        Ok(Self {
            conn,
            cancelled: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Returns an interrupt handle that can cancel a running statement from
    /// another thread (used by the request-level timeout watchdog).
    pub fn interrupt_handle(&self) -> rusqlite::InterruptHandle {
        self.conn.get_interrupt_handle()
    }

    /// Returns the persistent cancellation flag shared with this engine's
    /// blocking workers and SQLite progress handler. Setting it to `true`
    /// causes queued, idle, and in-flight operations to abort with an
    /// interrupted error.
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }

    /// Clears the persistent cancellation flag after a statement succeeded and
    /// its timeout watchdog has stopped, preventing a boundary-fired watchdog
    /// from poisoning subsequent operations on the same engine (S2).
    pub fn clear_cancelled(&self) {
        self.cancelled.store(false, Ordering::Release);
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn check_cancelled(&self) -> Result<(), SqlQueryError> {
        if self.is_cancelled() {
            return Err(SqlQueryError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT),
                Some("interrupted".to_string()),
            )));
        }
        Ok(())
    }

    /// Create a table with the given label and schema.
    pub fn create_table(&self, label: &str, schema: &TableSchema) -> Result<(), SqlQueryError> {
        self.check_cancelled()?;
        validate_identifier(label)?;
        let mut columns_ddl = Vec::with_capacity(schema.columns.len());
        for col in &schema.columns {
            validate_identifier(&col.name)?;
            columns_ddl.push(format!(
                "\"{}\" {}",
                col.name,
                col.fhir_type.sqlite_affinity()
            ));
        }
        let sql = if columns_ddl.is_empty() {
            // SQLite needs at least one column.
            format!("CREATE TABLE \"{label}\" (\"_empty\" TEXT)")
        } else {
            format!("CREATE TABLE \"{}\" ({})", label, columns_ddl.join(", "))
        };
        self.conn.execute(&sql, [])?;
        Ok(())
    }

    /// Creates a view named `label` that exposes every row and column of
    /// the existing table (or view) `source`, so a consumer's SQL can address
    /// that table under a second name without copying a single row. Both
    /// identifiers go through the same validation as [`Self::create_table`].
    /// The view lives in this request's in-memory database and disappears
    /// with it.
    pub fn create_view(&self, label: &str, source: &str) -> Result<(), SqlQueryError> {
        self.check_cancelled()?;
        validate_identifier(label)?;
        validate_identifier(source)?;
        self.conn.execute(
            &format!("CREATE VIEW \"{label}\" AS SELECT * FROM \"{source}\""),
            [],
        )?;
        self.check_cancelled()?;
        // SQLite defers a view's column/table resolution to first use (the
        // same forward-reference allowance it grants triggers), so a missing
        // `source` would otherwise go unnoticed until a caller later queries
        // `label`. Prepare (without running) a statement against the new
        // view right away so a missing `source` is reported from
        // `create_view` itself, and drop the unusable view instead of
        // leaving a dangling one behind.
        if let Err(e) = self.conn.prepare(&format!("SELECT * FROM \"{label}\"")) {
            let _ = self.conn.execute(&format!("DROP VIEW \"{label}\""), []);
            return Err(e.into());
        }
        Ok(())
    }

    /// Streams `rows` into `label` on a dedicated blocking thread, then
    /// hands the engine back to the caller.
    ///
    /// The engine (and the `rusqlite::Statement` the insert loop prepares)
    /// is not `Send` across an `.await` point, and the row stream is
    /// typically a `tokio::sync::mpsc` channel whose `recv` spends the
    /// polling task's cooperative budget on every item — draining more than
    /// 128 rows in an ordinary async task therefore starves the waker and
    /// hangs forever. Moving the whole operation into
    /// `tokio::task::spawn_blocking` sidesteps both problems: the engine
    /// crosses into a blocking-pool thread by value, the stream is driven
    /// with `Handle::block_on` (which resets the cooperative budget on every
    /// poll and is safe to use exactly because there is no scheduler to
    /// starve on that thread), and the engine is returned to the caller once
    /// the whole insert has completed.
    ///
    /// Returns `Ok((engine, n))` on success, where `n` is the number of rows
    /// inserted and the transaction has been committed. On `Err`, the
    /// transaction has already been rolled back and the engine is dropped;
    /// callers are expected to abort the current plan rather than keep using
    /// a half-populated database.
    pub async fn insert_rows<S>(
        self,
        label: &str,
        schema: &TableSchema,
        rows: Pin<Box<S>>,
        max_rows: usize,
    ) -> Result<(Self, usize), SqlQueryError>
    where
        S: Stream<Item = Result<Value, String>> + Send + 'static + ?Sized,
    {
        let label = label.to_string();
        let schema = schema.clone();
        tokio::task::spawn_blocking(move || {
            let handle = tokio::runtime::Handle::current();
            let mut engine = self;
            engine.check_cancelled()?;
            let inserted = engine.insert_rows_blocking(&label, &schema, rows, max_rows, &handle)?;
            Ok((engine, inserted))
        })
        .await
        .map_err(|e| SqlQueryError::Internal(format!("sqlquery worker panicked: {e}")))?
    }

    /// Synchronous body of [`Self::insert_rows`]. Runs entirely on the
    /// blocking thread `insert_rows` spawned; every `rows.next()` call
    /// (including the no-columns fast path) goes through `handle.block_on`
    /// instead of `.await`, since this function is not itself async.
    fn insert_rows_blocking<S>(
        &mut self,
        label: &str,
        schema: &TableSchema,
        mut rows: Pin<Box<S>>,
        max_rows: usize,
        handle: &tokio::runtime::Handle,
    ) -> Result<usize, SqlQueryError>
    where
        S: Stream<Item = Result<Value, String>> + Send + ?Sized,
    {
        self.check_cancelled()?;
        validate_identifier(label)?;
        for col in &schema.columns {
            validate_identifier(&col.name)?;
        }
        if schema.columns.is_empty() {
            // Drain the stream without inserting; nothing to persist.
            let mut n = 0usize;
            while let Some(item) = {
                self.check_cancelled()?;
                handle.block_on(rows.next())
            } {
                self.check_cancelled()?;
                item.map_err(SqlQueryError::SourceStream)?;
                n += 1;
                if n > max_rows {
                    return Err(SqlQueryError::RowCapExceeded { max: max_rows });
                }
            }
            return Ok(n);
        }

        let placeholders = std::iter::repeat_n("?", schema.columns.len())
            .collect::<Vec<_>>()
            .join(", ");
        let cols_quoted = schema
            .columns
            .iter()
            .map(|c| format!("\"{}\"", c.name))
            .collect::<Vec<_>>()
            .join(", ");
        let insert_sql = format!("INSERT INTO \"{label}\" ({cols_quoted}) VALUES ({placeholders})");

        let cancel_flag = Arc::clone(&self.cancelled);
        self.conn.progress_handler(
            PROGRESS_STEPS,
            Some(move || cancel_flag.load(Ordering::Relaxed)),
        )?;

        self.conn.execute("BEGIN", [])?;
        let mut inserted = 0usize;
        let result: Result<usize, SqlQueryError> = (|| {
            self.check_cancelled()?;
            let mut stmt = self.conn.prepare(&insert_sql)?;
            while let Some(item) = {
                self.check_cancelled()?;
                handle.block_on(rows.next())
            } {
                self.check_cancelled()?;
                let row = item.map_err(SqlQueryError::SourceStream)?;
                inserted += 1;
                if inserted > max_rows {
                    return Err(SqlQueryError::RowCapExceeded { max: max_rows });
                }
                let params: Vec<rusqlite::types::Value> = schema
                    .columns
                    .iter()
                    .map(|c| json_to_sqlite_value(&row, c))
                    .collect();
                let param_refs: Vec<&dyn ToSql> = params.iter().map(|v| v as &dyn ToSql).collect();
                self.check_cancelled()?;
                stmt.execute(params_from_iter(param_refs))?;
            }
            self.check_cancelled()?;
            Ok(inserted)
        })();
        let outcome = match result {
            Ok(n) => {
                self.conn.execute("COMMIT", [])?;
                Ok(n)
            }
            Err(e) => {
                let _ = self.conn.execute("ROLLBACK", []);
                Err(e)
            }
        };
        let _ = self.conn.progress_handler(0, None::<fn() -> bool>);
        outcome
    }

    /// Run a SELECT with named bindings and a row cap.
    ///
    /// The SQL is prepared and stepped under a SQLite authorizer that allows
    /// only reads (SELECT, column reads, recursive CTEs and calls to the
    /// functions [`sqlite_function_allowed`] accepts; a call to any other
    /// function is refused with [`SqlQueryError::NotSelect`] naming it).
    /// DML, DDL, PRAGMA, ATTACH/DETACH and transaction control, including an
    /// INSERT/UPDATE behind a `WITH` prefix, are refused with
    /// [`SqlQueryError::NotSelect`] before they run (#1799). VACUUM, which has
    /// no authorizer action, is refused by a `sqlite3_stmt_readonly` check on
    /// the prepared statement. The authorizer is removed before returning, so
    /// the engine's own `create_table` / `insert_rows` / `create_view`
    /// statements are unaffected.
    ///
    /// The statement also runs under [`CALLER_SQL_LIMITS`], which are put
    /// back before returning for the same reason: a table is as wide and its
    /// `INSERT` as long as the ViewDefinition it holds the rows of. Only
    /// [`MAX_SQL_VALUE_BYTES`] stays for the life of the engine, so it bounds
    /// the rows the engine inserts as well.
    pub fn execute_select(
        &mut self,
        sql: &str,
        bindings: &[BoundParam],
        max_rows: usize,
    ) -> Result<QueryResult, SqlQueryError> {
        self.check_cancelled()?;
        let refused: Arc<OnceLock<Refusal>> = Arc::default();
        let record = Arc::clone(&refused);
        let read_only = move |ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Function { function_name } if !sqlite_function_allowed(function_name) => {
                let _ = record.set(Refusal::Function(function_name.to_ascii_lowercase()));
                Authorization::Deny
            }
            AuthAction::Select
            | AuthAction::Read { .. }
            | AuthAction::Function { .. }
            | AuthAction::Recursive => Authorization::Allow,
            other => {
                let _ = record.set(Refusal::Statement(refused_statement_keyword(&other)));
                Authorization::Deny
            }
        };
        let saved = SavedSqlLimits::lower(&self.conn)?;
        let cancel_flag = Arc::clone(&self.cancelled);
        if let Err(e) = self.conn.progress_handler(
            PROGRESS_STEPS,
            Some(move || cancel_flag.load(Ordering::Relaxed)),
        ) {
            saved.restore(&self.conn);
            return Err(e.into());
        }
        // Fail closed: if the authorizer cannot be installed, run nothing.
        if let Err(e) = self.conn.authorizer(Some(read_only)) {
            let _ = self.conn.progress_handler(0, None::<fn() -> bool>);
            saved.restore(&self.conn);
            return Err(e.into());
        }
        let result = self.run_select(sql, bindings, max_rows);
        let removed = self
            .conn
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        let _ = self.conn.progress_handler(0, None::<fn() -> bool>);
        saved.restore(&self.conn);
        match refused.get() {
            Some(Refusal::Statement(keyword)) => Err(not_select(keyword)),
            Some(Refusal::Function(name)) => Err(SqlQueryError::NotSelect(format!(
                "the SQL function {name}() is not permitted"
            ))),
            None => result.and_then(|r| removed.map(|()| r).map_err(Into::into)),
        }
    }

    /// The body of [`Self::execute_select`], run while its authorizer is installed.
    fn run_select(
        &self,
        sql: &str,
        bindings: &[BoundParam],
        max_rows: usize,
    ) -> Result<QueryResult, SqlQueryError> {
        let mut stmt = self.conn.prepare(sql)?;
        // Second layer behind the authorizer: SQLite has no authorizer action
        // for VACUUM (and `sqlite3RunVacuum` clears the authorizer while it
        // runs), so `VACUUM INTO '<path>'` would write a file. The prepared
        // statement reports itself as not read-only for VACUUM and for any other
        // statement that would write.
        if !stmt.readonly() {
            return Err(not_select("non-SELECT"));
        }

        // Resolve each `:name` binding against the prepared statement's
        // parameter index. Names not referenced by the SQL are silently
        // ignored (the SQL may declare more params than it uses, or none).
        for b in bindings {
            let with_colon = format!(":{}", b.name);
            if let Some(idx) = stmt.parameter_index(&with_colon)? {
                stmt.raw_bind_parameter(idx, &b.value)?;
            }
        }

        read_query_result(&mut stmt, max_rows)
    }
}

/// Steps a prepared, already bound SELECT and collects at most `max_rows`
/// rows, with each column's FHIR type inferred from its values (a column of
/// NULLs or text is `string`).
///
/// A result longer than `max_rows` is cut, not an error: SoF v2 (spec PR
/// #353) lets a server silently cap a result at a server-defined maximum, and
/// caller-supplied `_limit` is pushed into `max_rows` the same way. When
/// `max_rows` is `0`, no rows are stepped and the statement's output column
/// names are still returned.
///
/// A result whose values pass [`MAX_SQL_RESULT_BYTES`] is an error,
/// [`SqlQueryError::ResultTooLarge`]: cutting it would return part of a row.
///
/// Shared by the embedded engine and by the SQLite backend, which runs a SQL
/// Query in the primary database with the same value mapping.
pub fn read_query_result(
    stmt: &mut rusqlite::Statement<'_>,
    max_rows: usize,
) -> Result<QueryResult, SqlQueryError> {
    read_query_result_within(stmt, max_rows, MAX_SQL_RESULT_BYTES)
}

/// Bytes one cell of a buffered result occupies whatever it holds, a NULL
/// included: its slot in the row. 72 in this workspace, where `serde_json`
/// has `preserve_order` (a `Value` holds an `IndexMap` inline); the book and
/// the `helios-rest` README state that figure, and a test pins it.
const BUFFERED_CELL_BYTES: usize = std::mem::size_of::<Option<Value>>();

/// What one value of a result adds to the byte count that
/// [`MAX_SQL_RESULT_BYTES`] bounds: the size it has once buffered.
fn buffered_bytes(value: rusqlite::types::ValueRef<'_>) -> usize {
    use rusqlite::types::ValueRef;
    let owned = match value {
        ValueRef::Null | ValueRef::Integer(_) | ValueRef::Real(_) => 0,
        ValueRef::Text(text) => text.len(),
        ValueRef::Blob(blob) => blob.len().div_ceil(3).saturating_mul(4),
    };
    BUFFERED_CELL_BYTES.saturating_add(owned)
}

/// [`read_query_result`] with the byte budget of the result as an argument.
fn read_query_result_within(
    stmt: &mut rusqlite::Statement<'_>,
    max_rows: usize,
    max_bytes: usize,
) -> Result<QueryResult, SqlQueryError> {
    let columns: Vec<String> = stmt.column_names().map(String::from).collect();
    // Pre-seed with String to be overwritten per row.
    let mut column_types: Vec<ColumnFhirType> = columns
        .iter()
        .map(|_| ColumnFhirType::String("string".to_string()))
        .collect();
    let mut rows_out: Vec<Vec<Option<Value>>> = Vec::new();
    let mut result_bytes = 0usize;

    if max_rows == 0 {
        return Ok(QueryResult {
            columns,
            column_types,
            rows: rows_out,
        });
    }

    let mut rows_iter = stmt.raw_query();
    while let Some(row) = rows_iter.next()? {
        let mut row_vals: Vec<Option<Value>> = Vec::with_capacity(columns.len());
        for (i, _) in columns.iter().enumerate() {
            result_bytes = result_bytes.saturating_add(buffered_bytes(row.get_ref(i)?));
            if result_bytes > max_bytes {
                return Err(SqlQueryError::ResultTooLarge { max_bytes });
            }
            let v: rusqlite::types::Value = row.get(i)?;
            let (json_val, inferred) = sqlite_value_to_json(v);
            if matches!(column_types[i], ColumnFhirType::String(_))
                && let Some(ft) = inferred
            {
                column_types[i] = ft;
            }
            row_vals.push(json_val);
        }
        rows_out.push(row_vals);
        if rows_out.len() >= max_rows {
            break;
        }
    }

    Ok(QueryResult {
        columns,
        column_types,
        rows: rows_out,
    })
}

/// Name the statement kind behind the first action the read-only authorizer
/// denied. SQLite authorizes a CREATE's INSERT into `sqlite_master` (and a
/// DROP's DELETE from it) before the CREATE or DROP itself, and a denial stops
/// at the first action, so those two writes are reported as CREATE and DROP.
fn refused_statement_keyword(action: &AuthAction<'_>) -> &'static str {
    match action {
        AuthAction::Insert { table_name } if table_name.starts_with("sqlite_") => "CREATE",
        AuthAction::Delete { table_name } if table_name.starts_with("sqlite_") => "DROP",
        AuthAction::Insert { .. } => "INSERT",
        AuthAction::Update { .. } => "UPDATE",
        AuthAction::Delete { .. } => "DELETE",
        AuthAction::Pragma { .. } => "PRAGMA",
        AuthAction::Attach { .. } => "ATTACH",
        AuthAction::Detach { .. } => "DETACH",
        _ => "non-SELECT",
    }
}

/// What the read-only authorizer refused first.
enum Refusal {
    /// A statement that is not a read, by its keyword.
    Statement(&'static str),
    /// A function a read may not call, by its name.
    Function(String),
}

fn not_select(keyword: &str) -> SqlQueryError {
    SqlQueryError::NotSelect(format!(
        "only SELECT queries are allowed; {keyword} statements are not permitted"
    ))
}

fn validate_identifier(name: &str) -> Result<(), SqlQueryError> {
    if name.contains('"') || name.is_empty() {
        return Err(SqlQueryError::InvalidIdentifier(name.to_string()));
    }
    Ok(())
}

fn json_to_sqlite_value(row: &Value, col: &ColumnSchema) -> rusqlite::types::Value {
    use rusqlite::types::Value as RV;
    let raw = row.get(&col.name).unwrap_or(&Value::Null);
    match raw {
        Value::Null => RV::Null,
        Value::Bool(b) => RV::Integer(if *b { 1 } else { 0 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                RV::Integer(i)
            } else if let Some(f) = n.as_f64() {
                RV::Real(f)
            } else {
                RV::Text(n.to_string())
            }
        }
        Value::String(s) => match col.fhir_type {
            ColumnFhirType::Integer | ColumnFhirType::Integer64 => s
                .parse::<i64>()
                .map(RV::Integer)
                .unwrap_or(RV::Text(s.clone())),
            ColumnFhirType::Decimal => s
                .parse::<f64>()
                .map(RV::Real)
                .unwrap_or(RV::Text(s.clone())),
            ColumnFhirType::Boolean => match s.as_str() {
                "true" | "1" => RV::Integer(1),
                "false" | "0" => RV::Integer(0),
                _ => RV::Text(s.clone()),
            },
            _ => RV::Text(s.clone()),
        },
        Value::Array(_) | Value::Object(_) => RV::Text(raw.to_string()),
    }
}

/// Maps a rusqlite value to JSON plus a best-guess `ColumnFhirType`. Useful
/// for output columns the engine produced (e.g. `SELECT COUNT(*)`).
fn sqlite_value_to_json(v: rusqlite::types::Value) -> (Option<Value>, Option<ColumnFhirType>) {
    use rusqlite::types::Value as RV;
    match v {
        RV::Null => (None, None),
        RV::Integer(i) => (Some(Value::Number(i.into())), Some(ColumnFhirType::Integer)),
        RV::Real(f) => (
            serde_json::Number::from_f64(f).map(Value::Number),
            Some(ColumnFhirType::Decimal),
        ),
        RV::Text(s) => (Some(Value::String(s)), None),
        RV::Blob(b) => (
            Some(Value::String(
                base64::engine::general_purpose::STANDARD.encode(b),
            )),
            Some(ColumnFhirType::Base64Binary),
        ),
    }
}

use base64::Engine as _;

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;
    use serde_json::json;

    fn schema(cols: &[(&str, ColumnFhirType)]) -> TableSchema {
        TableSchema {
            columns: cols
                .iter()
                .map(|(n, t)| ColumnSchema {
                    name: (*n).to_string(),
                    fhir_type: t.clone(),
                    ansi: None,
                })
                .collect(),
        }
    }

    fn is_too_big(err: &SqlQueryError) -> bool {
        matches!(
            err,
            SqlQueryError::Sqlite(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::TooBig
        )
    }

    #[test]
    fn a_value_past_the_length_limit_fails_the_statement() {
        let mut engine = InMemorySqlEngine::open().unwrap();
        let over = i64::from(MAX_SQL_VALUE_BYTES) + 1;
        for sql in [
            "SELECT length(zeroblob(900000000)) AS n".to_string(),
            "SELECT length(randomblob(200000000)) AS n".to_string(),
            "SELECT length(printf('%.*c', 900000000, 'x')) AS n".to_string(),
            format!("SELECT length(zeroblob({over})) AS n"),
            format!("SELECT length(randomblob({over})) AS n"),
        ] {
            let err = match engine.execute_select(&sql, &[], 10) {
                Ok(result) => panic!("{sql}: expected a refusal, got {:?}", result.rows),
                Err(e) => e,
            };
            assert!(is_too_big(&err), "{sql}: {err}");
            assert!(err.to_string().contains("too big"), "{sql}: {err}");
        }
    }

    #[test]
    fn a_value_under_the_length_limit_is_returned() {
        let mut engine = InMemorySqlEngine::open().unwrap();
        let result = engine
            .execute_select(
                "SELECT length(randomblob(1000000)) AS n, length(printf('%.*c', 1000000, 'x')) AS m",
                &[],
                10,
            )
            .unwrap();
        assert_eq!(
            result.rows,
            vec![vec![Some(json!(1_000_000)), Some(json!(1_000_000))]]
        );
    }

    fn rows_of(rows: usize, value: &str) -> String {
        format!(
            "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT {rows}) \
             SELECT {value} FROM c"
        )
    }

    /// #3768: 12 rows with one value of about 100 MB each end at the result
    /// budget instead of being buffered.
    #[test]
    fn a_result_past_the_byte_budget_fails_the_statement() {
        let mut engine = InMemorySqlEngine::open().unwrap();
        let sql = rows_of(12, "printf('%.*c', 100000000, 'x') AS v");
        let err = match engine.execute_select(&sql, &[], 1000) {
            Ok(result) => panic!("expected a refusal, got {} rows", result.rows.len()),
            Err(e) => e,
        };
        assert!(
            matches!(
                err,
                SqlQueryError::ResultTooLarge {
                    max_bytes: MAX_SQL_RESULT_BYTES
                }
            ),
            "{err}"
        );
        assert!(
            err.to_string().contains(&MAX_SQL_RESULT_BYTES.to_string()),
            "{err}"
        );
        let result = engine.execute_select("SELECT 1 AS n", &[], 10).unwrap();
        assert_eq!(result.rows, vec![vec![Some(json!(1))]]);
    }

    #[test]
    fn a_result_inside_the_byte_budget_is_returned() {
        let mut engine = InMemorySqlEngine::open().unwrap();
        let result = engine
            .execute_select(&rows_of(12, "printf('%.*c', 1000000, 'x') AS v"), &[], 1000)
            .unwrap();
        assert_eq!(result.rows.len(), 12);
    }

    /// The budget counts the slot of every cell, plus the bytes of text and
    /// the base64 form of a BLOB, over every row and column.
    #[test]
    fn the_byte_budget_counts_what_the_result_buffers() {
        let conn = Connection::open_in_memory().unwrap();
        let read = |sql: &str, max_bytes: usize| {
            let mut stmt = conn.prepare(sql).unwrap();
            read_query_result_within(&mut stmt, 1000, max_bytes).map(|result| result.rows.len())
        };
        const CELL: usize = BUFFERED_CELL_BYTES;
        for (sql, bytes) in [
            (rows_of(10, "'abcde' AS v"), 10 * (CELL + 5)),
            (rows_of(10, "x AS n, 1.5 AS r, NULL AS z"), 30 * CELL),
            ("SELECT zeroblob(4) AS b".to_string(), CELL + 8),
            (
                "SELECT 'abc' AS a, 'de' AS b, zeroblob(3) AS c".to_string(),
                3 * CELL + 9,
            ),
        ] {
            assert!(read(&sql, bytes).is_ok(), "{sql} fits {bytes} bytes");
            let under = bytes - 1;
            let err = read(&sql, under).expect_err("one byte under what the result holds");
            assert!(
                matches!(err, SqlQueryError::ResultTooLarge { max_bytes } if max_bytes == under),
                "{sql}: {err}"
            );
        }
        assert_eq!(
            read(&rows_of(10, "'abcde' AS v"), 10 * (CELL + 5)).unwrap(),
            10
        );
    }

    /// #3913: a wide result of NULLs holds a slot per cell, so it ends at the
    /// result budget like any other instead of counting as nothing.
    #[test]
    fn a_wide_result_of_nulls_past_the_byte_budget_fails_the_statement() {
        let nulls = (0..500)
            .map(|n| format!("NULL AS c{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        let cells_in_budget = MAX_SQL_RESULT_BYTES / BUFFERED_CELL_BYTES;
        let mut engine = InMemorySqlEngine::open().unwrap();

        let fits = engine
            .execute_select(&rows_of(1_000, &nulls), &[], 100_000)
            .unwrap();
        assert_eq!(fits.rows.len(), 1_000);

        let rows = cells_in_budget / 500 + 1;
        let err = match engine.execute_select(&rows_of(rows, &nulls), &[], 100_000) {
            Ok(result) => panic!("expected a refusal, got {} rows", result.rows.len()),
            Err(e) => e,
        };
        assert!(
            matches!(
                err,
                SqlQueryError::ResultTooLarge {
                    max_bytes: MAX_SQL_RESULT_BYTES
                }
            ),
            "{err}"
        );
    }

    /// The book and the `helios-rest` README say a cell counts 72 bytes and
    /// that 37 columns of NULLs or numbers fit at the default row limit. If
    /// a `serde_json` feature changes the size of a `Value`, correct both.
    #[test]
    fn the_documented_cell_size_is_the_one_counted() {
        assert_eq!(BUFFERED_CELL_BYTES, 72);
        assert_eq!(MAX_SQL_RESULT_BYTES / BUFFERED_CELL_BYTES / 100_000, 37);
    }

    /// Rows past `max_rows` are not read, so they do not count.
    #[test]
    fn rows_past_the_row_limit_do_not_count_toward_the_byte_budget() {
        let conn = Connection::open_in_memory().unwrap();
        let mut stmt = conn.prepare(&rows_of(10, "'abcde' AS v")).unwrap();
        let result = read_query_result_within(&mut stmt, 2, 2 * (BUFFERED_CELL_BYTES + 5)).unwrap();
        assert_eq!(result.rows.len(), 2);
    }

    /// One statement past each lowered limit of [`CALLER_SQL_LIMITS`], named
    /// by the text SQLite refuses it with.
    fn statements_over_a_limit() -> Vec<(&'static str, String)> {
        vec![
            (
                "statement too long",
                format!(
                    "SELECT 1 AS n /* {} */",
                    "x".repeat(MAX_SQL_STATEMENT_BYTES as usize)
                ),
            ),
            (
                "LIKE or GLOB pattern too complex",
                format!(
                    "SELECT 'a' LIKE '{}' AS n",
                    "x".repeat(MAX_SQL_LIKE_PATTERN_BYTES as usize + 1)
                ),
            ),
            (
                "too many terms in compound SELECT",
                format!(
                    "SELECT 1 AS n{}",
                    " UNION ALL SELECT 1".repeat(MAX_SQL_COMPOUND_SELECT_TERMS as usize)
                ),
            ),
        ]
    }

    fn engine_limits(engine: &InMemorySqlEngine) -> Vec<i32> {
        CALLER_SQL_LIMITS
            .iter()
            .map(|(limit, _)| engine.conn.limit(*limit).unwrap())
            .collect()
    }

    #[test]
    fn a_statement_over_a_caller_sql_limit_fails_with_an_error() {
        let mut engine = InMemorySqlEngine::open().unwrap();
        for (expected, sql) in statements_over_a_limit() {
            let err = match engine.execute_select(&sql, &[], 10) {
                Ok(result) => panic!("{expected}: expected a refusal, got {:?}", result.rows),
                Err(e) => e,
            };
            assert!(matches!(err, SqlQueryError::Sqlite(_)), "{expected}");
            let message = err.to_string();
            assert!(
                message.contains(expected),
                "{expected}: {}",
                message.chars().take(200).collect::<String>()
            );
        }
        let result = engine.execute_select("SELECT 1 AS n", &[], 10).unwrap();
        assert_eq!(result.rows, vec![vec![Some(json!(1))]]);
    }

    #[test]
    fn a_statement_inside_the_caller_sql_limits_runs() {
        let mut engine = InMemorySqlEngine::open().unwrap();
        for sql in [
            format!(
                "SELECT 'a' LIKE '{}' AS n",
                "x".repeat(MAX_SQL_LIKE_PATTERN_BYTES as usize / 2)
            ),
            format!(
                "SELECT 1 AS n{}",
                " UNION ALL SELECT 1".repeat(MAX_SQL_COMPOUND_SELECT_TERMS as usize / 2)
            ),
        ] {
            if let Err(e) = engine.execute_select(&sql, &[], 1000) {
                panic!("{sql}: {e}");
            }
        }
    }

    #[test]
    fn execute_select_puts_the_engine_limits_back() {
        let mut engine = InMemorySqlEngine::open().unwrap();
        let before = engine_limits(&engine);
        for (index, (_, lowered)) in CALLER_SQL_LIMITS.iter().enumerate() {
            if index == 0 {
                assert_eq!(before[index], MAX_SQL_VALUE_BYTES);
            } else {
                assert!(before[index] > *lowered, "limit {index}");
            }
        }

        engine.execute_select("SELECT 1 AS n", &[], 10).unwrap();
        assert_eq!(engine_limits(&engine), before);

        for (expected, sql) in statements_over_a_limit() {
            assert!(engine.execute_select(&sql, &[], 10).is_err(), "{expected}");
            assert_eq!(engine_limits(&engine), before, "{expected}");
        }

        assert!(
            engine
                .execute_select("DELETE FROM sqlite_master", &[], 10)
                .is_err()
        );
        assert_eq!(engine_limits(&engine), before);
    }

    /// A dependency's table and its `INSERT` are HFS's own statements, as wide
    /// and as long as the ViewDefinition asks: [`MAX_SQL_STATEMENT_BYTES`]
    /// bounds the caller's statement only.
    #[tokio::test]
    async fn engine_setup_is_not_bound_by_the_statement_length_limit() {
        const COLUMNS: usize = 64;
        let name_bytes = MAX_SQL_STATEMENT_BYTES as usize / COLUMNS + 1024;
        let table = TableSchema {
            columns: (0..COLUMNS)
                .map(|c| ColumnSchema {
                    name: format!("c{c}_{}", "x".repeat(name_bytes)),
                    fhir_type: ColumnFhirType::Integer,
                    ansi: None,
                })
                .collect(),
        };
        let engine = InMemorySqlEngine::open().unwrap();
        engine.create_table("wide", &table).unwrap();
        let rows = stream::iter(vec![Ok::<Value, String>(json!({}))]);
        let (mut engine, inserted) = engine
            .insert_rows("wide", &table, Box::pin(rows), 10)
            .await
            .unwrap();
        assert_eq!(inserted, 1);
        engine.create_view("w", "wide").unwrap();
        let result = engine
            .execute_select("SELECT COUNT(*) AS c FROM w", &[], 10)
            .unwrap();
        assert_eq!(result.rows, vec![vec![Some(json!(1))]]);
    }

    /// As many dependencies as `HFS_SOF_SQLQUERY_MAX_VDS` allows by default,
    /// each 64 columns wide, read by one statement under the caller SQL
    /// limits.
    #[tokio::test]
    async fn the_widest_plan_runs_under_the_caller_sql_limits() {
        const VIEWS: usize = 16;
        const COLUMNS: usize = 64;
        const ROWS: usize = 3;
        let table = TableSchema {
            columns: (0..COLUMNS)
                .map(|c| ColumnSchema {
                    name: if c == 0 {
                        "id".to_string()
                    } else {
                        format!("c{c}")
                    },
                    fhir_type: if c == 0 {
                        ColumnFhirType::String("id".to_string())
                    } else {
                        ColumnFhirType::Integer
                    },
                    ansi: None,
                })
                .collect(),
        };
        let mut engine = InMemorySqlEngine::open().unwrap();
        for v in 0..VIEWS {
            let name = format!("__sof_node_{v}");
            engine.create_table(&name, &table).unwrap();
            let rows = stream::iter((0..ROWS).map(|r| {
                let mut row = serde_json::Map::new();
                row.insert("id".to_string(), json!(format!("r{r}")));
                for c in 1..COLUMNS {
                    row.insert(format!("c{c}"), json!(r * c));
                }
                Ok::<Value, String>(Value::Object(row))
            }));
            let (returned, inserted) = engine
                .insert_rows(&name, &table, Box::pin(rows), 10)
                .await
                .unwrap();
            assert_eq!(inserted, ROWS);
            returned.create_view(&format!("v{v}"), &name).unwrap();
            engine = returned;
        }

        let joins: String = (1..VIEWS)
            .map(|v| format!(" JOIN v{v} ON v{v}.id = v0.id"))
            .collect();
        let result = engine
            .execute_select(
                &format!("SELECT * FROM v0{joins} WHERE v0.c1 >= 0 ORDER BY v0.id"),
                &[],
                100,
            )
            .unwrap();
        assert_eq!(result.columns.len(), VIEWS * COLUMNS);
        assert_eq!(result.rows.len(), ROWS);
        assert_eq!(result.rows[0][0], Some(json!("r0")));

        let union: String = (0..VIEWS)
            .map(|v| format!("SELECT id, c1 + c2 AS n FROM v{v}"))
            .collect::<Vec<_>>()
            .join(" UNION ALL ");
        let result = engine.execute_select(&union, &[], 100).unwrap();
        assert_eq!(result.rows.len(), VIEWS * ROWS);
    }

    #[test]
    fn union_schema_keeps_first_declarations_in_traversal_order() {
        let view = json!({"select": [{
            "column": [{"name": "active", "type": "boolean"}],
            "select": [{"column": [{"name": "id", "type": "id"}]}],
            "unionAll": [
                {"column": [{"name": "id", "type": "string"}, {"name": "score", "type": "integer"}]},
                {"column": [{"name": "score", "type": "decimal"}, {"name": "id", "type": "string"}]}
            ]
        }]});
        let actual = TableSchema::from_view_definition(&view)
            .columns
            .into_iter()
            .map(|c| (c.name, c.fhir_type))
            .collect::<Vec<_>>();
        // TableSchema derives a table; it does not validate branch schemas.
        // Even conflicting later declarations cannot replace the first type.
        assert_eq!(
            actual,
            vec![
                ("active".to_string(), ColumnFhirType::Boolean),
                ("id".to_string(), ColumnFhirType::String("id".to_string())),
                ("score".to_string(), ColumnFhirType::Integer),
            ]
        );
    }

    #[test]
    fn non_union_schema_is_unchanged() {
        let view = json!({"select": [
            {"column": [{"name": "id", "type": "id"}],
             "select": [{"column": [{"name": "active", "type": "boolean"}]}]},
            {"forEach": "name", "column": [{"name": "family"}, {"name": "score", "type": "integer"}]}
        ]});
        let actual = TableSchema::from_view_definition(&view)
            .columns
            .into_iter()
            .map(|c| (c.name, c.fhir_type))
            .collect::<Vec<_>>();
        assert_eq!(
            actual,
            vec![
                ("id".to_string(), ColumnFhirType::String("id".to_string())),
                ("active".to_string(), ColumnFhirType::Boolean),
                (
                    "family".to_string(),
                    ColumnFhirType::String("string".to_string())
                ),
                ("score".to_string(), ColumnFhirType::Integer),
            ]
        );
    }

    #[tokio::test]
    async fn union_dependency_table_has_unique_columns_and_aligned_rows() {
        let view = json!({"select": [{"unionAll": [
            {"column": [{"name": "id", "type": "string"}, {"name": "score", "type": "integer"}]},
            {"column": [{"name": "score", "type": "integer"}, {"name": "id", "type": "string"}]}
        ]}]});
        let schema = TableSchema::from_view_definition(&view);
        let engine = InMemorySqlEngine::open().unwrap();
        engine.create_table("union_rows", &schema).unwrap();
        // The materializer reads by key, even when a producer's declaration
        // and JSON object orders differ. Duplicate rows must survive.
        let rows = stream::iter(vec![
            Ok(json!({"id": "p1", "score": 1})),
            Ok(json!({"id": "p2", "score": 2})),
            Ok(json!({"score": 1, "id": "p1"})),
            Ok(json!({"score": 2, "id": "p2"})),
        ]);
        let (mut engine, inserted) = engine
            .insert_rows("union_rows", &schema, Box::pin(rows), 10)
            .await
            .unwrap();
        assert_eq!(inserted, 4);
        let result = engine
            .execute_select("SELECT * FROM union_rows ORDER BY score", &[], 10)
            .unwrap();
        assert_eq!(result.columns, vec!["id", "score"]);
        assert_eq!(
            result.rows,
            vec![
                vec![Some(json!("p1")), Some(json!(1))],
                vec![Some(json!("p1")), Some(json!(1))],
                vec![Some(json!("p2")), Some(json!(2))],
                vec![Some(json!("p2")), Some(json!(2))],
            ]
        );
    }

    #[tokio::test]
    async fn round_trip_basic() {
        let engine = InMemorySqlEngine::open().unwrap();
        let s = schema(&[
            ("id", ColumnFhirType::String("id".into())),
            ("n", ColumnFhirType::Integer),
        ]);
        engine.create_table("patients", &s).unwrap();
        let rows = stream::iter(vec![
            Ok(json!({"id": "a", "n": 1})),
            Ok(json!({"id": "b", "n": 2})),
        ]);
        let (mut engine, inserted) = engine
            .insert_rows("patients", &s, Box::pin(rows), 10)
            .await
            .unwrap();
        assert_eq!(inserted, 2);
        let result = engine
            .execute_select("SELECT id, n FROM patients ORDER BY n", &[], 10)
            .unwrap();
        assert_eq!(result.columns, vec!["id", "n"]);
        assert_eq!(result.rows.len(), 2);
        assert_eq!(result.rows[0][0], Some(Value::String("a".into())));
        assert_eq!(result.rows[0][1], Some(Value::Number(1.into())));
    }

    #[tokio::test]
    async fn null_handling() {
        let engine = InMemorySqlEngine::open().unwrap();
        let s = schema(&[
            ("id", ColumnFhirType::String("id".into())),
            ("age", ColumnFhirType::Integer),
        ]);
        engine.create_table("t", &s).unwrap();
        let rows = stream::iter(vec![Ok(json!({"id": "a"}))]); // age missing
        let (mut engine, _inserted) = engine
            .insert_rows("t", &s, Box::pin(rows), 10)
            .await
            .unwrap();
        let result = engine
            .execute_select("SELECT id, age FROM t", &[], 10)
            .unwrap();
        assert_eq!(result.rows[0][1], None);
    }

    #[tokio::test]
    async fn row_cap_exceeded() {
        let engine = InMemorySqlEngine::open().unwrap();
        let s = schema(&[("n", ColumnFhirType::Integer)]);
        engine.create_table("t", &s).unwrap();
        let rows = stream::iter((0..10).map(|i| Ok(json!({"n": i}))));
        // `Result<(InMemorySqlEngine, usize), _>` doesn't implement `Debug`
        // (the engine wraps a `rusqlite::Connection`, which doesn't), so
        // `unwrap_err()` isn't available here; match instead.
        let err = match engine.insert_rows("t", &s, Box::pin(rows), 3).await {
            Ok(_) => panic!("expected RowCapExceeded"),
            Err(e) => e,
        };
        assert!(matches!(err, SqlQueryError::RowCapExceeded { max: 3 }));
    }

    #[tokio::test]
    async fn insert_rows_reports_stream_error_as_source_stream() {
        // A `SofRunner`'s row stream fails mid-materialization (storage
        // error, backend statement timeout, lost connection). This must be
        // reported as `SourceStream`, not folded into `MalformedLibrary` —
        // the Library and its ViewDefinitions are perfectly well-formed.
        let engine = InMemorySqlEngine::open().unwrap();
        let s = schema(&[("id", ColumnFhirType::String("id".into()))]);
        engine.create_table("t", &s).unwrap();
        let ok_rows = (0..200).map(|i| Ok(json!({"id": format!("p{i}")})));
        let rows = stream::iter(
            ok_rows.chain(std::iter::once(Err("connection reset by peer".to_string()))),
        );
        let err = match engine.insert_rows("t", &s, Box::pin(rows), 10_000).await {
            Ok(_) => panic!("expected SourceStream"),
            Err(e) => e,
        };
        let SqlQueryError::SourceStream(msg) = &err else {
            panic!("expected SourceStream, got {err:?}");
        };
        assert!(
            msg.contains("connection reset by peer"),
            "unexpected message: {msg}"
        );
        assert!(
            format!("{err}").starts_with("dependency source failed: "),
            "unexpected display: {err}"
        );
    }

    #[tokio::test]
    async fn execute_select_silently_truncates_at_max_rows() {
        // SoF v2 PR #353: the server's hard cap silently truncates the
        // result set; it must not error.
        let engine = InMemorySqlEngine::open().unwrap();
        let s = schema(&[("n", ColumnFhirType::Integer)]);
        engine.create_table("t", &s).unwrap();
        let rows = stream::iter((1..=10).map(|i| Ok(json!({"n": i}))));
        let (mut engine, _inserted) = engine
            .insert_rows("t", &s, Box::pin(rows), 100)
            .await
            .unwrap();
        let result = engine
            .execute_select("SELECT n FROM t ORDER BY n", &[], 4)
            .unwrap();
        assert_eq!(result.rows.len(), 4);
        assert_eq!(result.rows[0][0], Some(Value::Number(1.into())));
        assert_eq!(result.rows[3][0], Some(Value::Number(4.into())));
    }

    #[test]
    fn rejects_quote_in_identifier() {
        let engine = InMemorySqlEngine::open().unwrap();
        let s = schema(&[("a", ColumnFhirType::Integer)]);
        let err = engine.create_table("bad\"name", &s).unwrap_err();
        assert!(matches!(err, SqlQueryError::InvalidIdentifier(_)));
    }

    #[tokio::test]
    async fn named_bindings_filter() {
        let engine = InMemorySqlEngine::open().unwrap();
        let s = schema(&[("n", ColumnFhirType::Integer)]);
        engine.create_table("t", &s).unwrap();
        let rows = stream::iter((1..=5).map(|i| Ok(json!({"n": i}))));
        let (mut engine, _inserted) = engine
            .insert_rows("t", &s, Box::pin(rows), 100)
            .await
            .unwrap();
        let bindings = vec![BoundParam {
            name: "min".to_string(),
            value: rusqlite::types::Value::Integer(3),
            fhir_type: "integer".to_string(),
        }];
        let result = engine
            .execute_select("SELECT n FROM t WHERE n >= :min ORDER BY n", &bindings, 100)
            .unwrap();
        assert_eq!(result.rows.len(), 3);
    }

    /// Regression test for the hang this ticket fixes. A real runner (see
    /// `crates/persistence/src/sof/sqlite.rs`) feeds `insert_rows` through a
    /// `tokio::sync::mpsc` channel from a `spawn_blocking` producer. Each
    /// `recv` on that channel spends one unit of the polling task's
    /// cooperative budget (128 per poll, tokio's `coop` module); once it ran
    /// out at row 129, the old executor-blocking implementation (draining
    /// the stream via the `futures` crate's synchronous executor) never woke
    /// up again. 1,000 rows is comfortably past
    /// that threshold — `futures::stream::iter` would not reproduce this,
    /// since it never touches the cooperative budget.
    ///
    /// The consumer runs inside `tokio::spawn` (not directly `.await`ed) and
    /// the `JoinHandle` is wrapped in `tokio::time::timeout`: on a
    /// single-threaded runtime (`main`, the pre-fix binary) this test would
    /// otherwise hang forever instead of failing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn insert_rows_drains_tokio_mpsc_stream_past_coop_budget() {
        const ROW_COUNT: i64 = 1000;
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Value, String>>(256);

        tokio::task::spawn_blocking(move || {
            for i in 0..ROW_COUNT {
                let row = json!({"id": format!("p{i}"), "n": i});
                if tx.blocking_send(Ok(row)).is_err() {
                    break;
                }
            }
        });

        let consumer = tokio::spawn(async move {
            let engine = InMemorySqlEngine::open().unwrap();
            let s = schema(&[
                ("id", ColumnFhirType::String("id".into())),
                ("n", ColumnFhirType::Integer),
            ]);
            engine.create_table("t", &s).unwrap();
            let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
            let (mut engine, inserted) = engine
                .insert_rows("t", &s, Box::pin(stream), 10_000)
                .await
                .unwrap();
            let count = engine
                .execute_select("SELECT COUNT(*) AS c FROM t", &[], 10)
                .unwrap();
            (inserted, count)
        });

        let (inserted, count) = tokio::time::timeout(std::time::Duration::from_secs(10), consumer)
            .await
            .expect("insert_rows must not hang past the cooperative budget")
            .expect("consumer task must not panic");

        assert_eq!(inserted, ROW_COUNT as usize);
        assert_eq!(count.rows[0][0], Some(Value::Number(ROW_COUNT.into())));
    }

    #[test]
    fn code_returns_the_representative_fhir_type_code() {
        assert_eq!(ColumnFhirType::Boolean.code(), "boolean");
        assert_eq!(ColumnFhirType::Integer.code(), "integer");
        assert_eq!(ColumnFhirType::Decimal.code(), "decimal");
        // `from_code`'s own family members collapse to the same
        // representative code `code()` reports back.
        assert_eq!(ColumnFhirType::from_code("positiveInt").code(), "integer");
        // `String` returns the exact code it was built from, never a
        // generic "string".
        assert_eq!(ColumnFhirType::String("id".into()).code(), "id");
    }

    fn tagged_view(ty: &str, tag: Option<&str>) -> Value {
        let mut col = json!({"name": "c", "path": "x", "type": ty});
        if let Some(t) = tag {
            col["tag"] = json!([{"name": "ansi/type", "value": t}]);
        }
        json!({"select": [{"column": [col]}]})
    }

    fn affinity_of(view: &Value) -> &'static str {
        let schema = TableSchema::try_from_view_definition(view).unwrap();
        schema.columns[0].fhir_type.sqlite_affinity()
    }

    #[test]
    fn default_affinities_for_decimal_instant_integer64() {
        // decimal stays REAL on purpose: TEXT affinity would make `WHERE d > 5`
        // compare as text. instant is TEXT, integer64 is INTEGER.
        assert_eq!(affinity_of(&tagged_view("decimal", None)), "REAL");
        assert_eq!(affinity_of(&tagged_view("instant", None)), "TEXT");
        assert_eq!(affinity_of(&tagged_view("integer64", None)), "INTEGER");
        assert_eq!(affinity_of(&tagged_view("base64Binary", None)), "TEXT");
    }

    #[test]
    fn ansi_type_tag_overrides_affinity() {
        assert_eq!(
            affinity_of(&tagged_view("decimal", Some("VARCHAR"))),
            "TEXT"
        );
        assert_eq!(
            affinity_of(&tagged_view("integer", Some("bigint"))),
            "INTEGER"
        );
        assert_eq!(
            affinity_of(&tagged_view("integer", Some("DOUBLE PRECISION"))),
            "REAL"
        );
        assert_eq!(
            affinity_of(&tagged_view("integer64", Some("varchar"))),
            "TEXT"
        );
        assert_eq!(affinity_of(&tagged_view("date", Some("DATE"))), "TEXT");
    }

    #[test]
    fn ansi_type_tag_override_keeps_exact_fhir_type_when_it_already_fits() {
        let s = TableSchema::try_from_view_definition(&tagged_view("integer64", Some("BIGINT")))
            .unwrap();
        assert_eq!(s.columns[0].fhir_type, ColumnFhirType::Integer64);
        let s =
            TableSchema::try_from_view_definition(&tagged_view("code", Some("VARCHAR"))).unwrap();
        assert_eq!(s.columns[0].fhir_type.code(), "code");
        let s = TableSchema::try_from_view_definition(&tagged_view("instant", Some("TIMESTAMP")))
            .unwrap();
        assert_eq!(s.columns[0].fhir_type, ColumnFhirType::Instant);
    }

    #[test]
    fn invalid_tag_is_rejected_by_try_and_ignored_by_infallible_constructor() {
        let bad_value = tagged_view("decimal", Some("GEOMETRY"));
        let incompatible = tagged_view("decimal", Some("INT"));
        for view in [&bad_value, &incompatible] {
            let err = TableSchema::try_from_view_definition(view).unwrap_err();
            assert!(matches!(err, SofError::InvalidViewDefinition(_)));
            let s = TableSchema::from_view_definition(view);
            assert_eq!(s.columns[0].fhir_type, ColumnFhirType::Decimal);
        }
    }

    #[test]
    fn decimal_binding_keeps_numbers_numeric_and_override_binds_as_text() {
        use rusqlite::types::Value as RV;
        let decimal = ColumnSchema {
            name: "c".into(),
            fhir_type: ColumnFhirType::Decimal,
            ansi: None,
        };
        assert_eq!(
            json_to_sqlite_value(&json!({"c": "1.5"}), &decimal),
            RV::Real(1.5)
        );
        let integer64 = ColumnSchema {
            name: "c".into(),
            fhir_type: ColumnFhirType::Integer64,
            ansi: None,
        };
        assert_eq!(
            json_to_sqlite_value(&json!({"c": "9007199254740993"}), &integer64),
            RV::Integer(9_007_199_254_740_993)
        );
        let instant = ColumnSchema {
            name: "c".into(),
            fhir_type: ColumnFhirType::Instant,
            ansi: None,
        };
        assert_eq!(
            json_to_sqlite_value(&json!({"c": "2024-01-01T00:00:00Z"}), &instant),
            RV::Text("2024-01-01T00:00:00Z".into())
        );
        // A VARCHAR override on a decimal column binds the lexical form as text.
        let overridden =
            TableSchema::try_from_view_definition(&tagged_view("decimal", Some("VARCHAR")))
                .unwrap()
                .columns
                .remove(0);
        assert_eq!(
            json_to_sqlite_value(&json!({"c": "1.50"}), &overridden),
            RV::Text("1.50".into())
        );
    }

    #[test]
    fn schema_from_vd_select_columns() {
        let vd = json!({
            "select": [{
                "column": [
                    {"name": "id", "type": "id"},
                    {"name": "n", "type": "integer"}
                ]
            }]
        });
        let s = TableSchema::from_view_definition(&vd);
        assert_eq!(s.columns.len(), 2);
        assert_eq!(s.columns[0].name, "id");
        assert!(matches!(s.columns[1].fhir_type, ColumnFhirType::Integer));
    }

    #[test]
    fn schema_walks_nested_selects_and_union() {
        let vd = json!({
            "select": [{
                "column": [{"name": "a"}],
                "select": [{"column": [{"name": "b"}]}],
                "unionAll": [{"column": [{"name": "c"}]}]
            }]
        });
        let s = TableSchema::from_view_definition(&vd);
        assert_eq!(
            s.columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>(),
            vec!["a", "b", "c"]
        );
    }

    #[tokio::test]
    async fn create_view_exposes_source_rows_and_columns() {
        let engine = InMemorySqlEngine::open().unwrap();
        let s = schema(&[
            ("id", ColumnFhirType::String("id".into())),
            ("n", ColumnFhirType::Integer),
        ]);
        engine.create_table("t", &s).unwrap();
        let rows = stream::iter(vec![
            Ok(json!({"id": "a", "n": 1})),
            Ok(json!({"id": "b", "n": 2})),
            Ok(json!({"id": "c", "n": 3})),
        ]);
        let (mut engine, inserted) = engine
            .insert_rows("t", &s, Box::pin(rows), 10)
            .await
            .unwrap();
        assert_eq!(inserted, 3);
        engine.create_view("v", "t").unwrap();

        let from_view = engine
            .execute_select("SELECT id, n FROM v ORDER BY n", &[], 100)
            .unwrap();
        let from_table = engine
            .execute_select("SELECT id, n FROM t ORDER BY n", &[], 100)
            .unwrap();
        assert_eq!(from_view.rows.len(), 3);
        assert_eq!(from_view.rows, from_table.rows);
        assert_eq!(from_view.rows[0][0], Some(Value::String("a".into())));
        assert_eq!(from_view.rows[0][1], Some(Value::Number(1.into())));
        assert_eq!(from_view.rows[2][0], Some(Value::String("c".into())));
        assert_eq!(from_view.rows[2][1], Some(Value::Number(3.into())));
    }

    #[tokio::test]
    async fn create_view_reports_the_same_inferred_column_types_as_the_table() {
        let engine = InMemorySqlEngine::open().unwrap();
        let s = schema(&[
            ("id", ColumnFhirType::String("id".into())),
            ("n", ColumnFhirType::Integer),
        ]);
        engine.create_table("t", &s).unwrap();
        let rows = stream::iter(vec![
            Ok(json!({"id": "a", "n": 1})),
            Ok(json!({"id": "b", "n": 2})),
            Ok(json!({"id": "c", "n": 3})),
        ]);
        let (mut engine, _inserted) = engine
            .insert_rows("t", &s, Box::pin(rows), 10)
            .await
            .unwrap();
        engine.create_view("v", "t").unwrap();

        let from_view = engine.execute_select("SELECT * FROM v", &[], 100).unwrap();
        let from_table = engine.execute_select("SELECT * FROM t", &[], 100).unwrap();
        assert_eq!(from_view.columns, from_table.columns);
        assert_eq!(from_view.column_types.len(), from_table.column_types.len());
        for (view_ty, table_ty) in from_view.column_types.iter().zip(&from_table.column_types) {
            assert_eq!(view_ty.code(), table_ty.code());
        }
    }

    #[test]
    fn create_view_over_empty_schema_table_works() {
        let mut engine = InMemorySqlEngine::open().unwrap();
        let s = TableSchema { columns: vec![] };
        engine.create_table("e", &s).unwrap();
        engine.create_view("ve", "e").unwrap();
        let result = engine
            .execute_select("SELECT COUNT(*) AS c FROM ve", &[], 100)
            .unwrap();
        assert_eq!(result.rows[0][0], Some(Value::Number(0.into())));
    }

    #[test]
    fn create_view_rejects_invalid_identifiers() {
        let engine = InMemorySqlEngine::open().unwrap();
        let s = schema(&[("a", ColumnFhirType::Integer)]);
        engine.create_table("t", &s).unwrap();

        let err = engine.create_view("bad\"name", "t").unwrap_err();
        assert!(matches!(err, SqlQueryError::InvalidIdentifier(_)));

        let err = engine.create_view("v", "").unwrap_err();
        assert!(matches!(err, SqlQueryError::InvalidIdentifier(_)));
    }

    #[test]
    fn create_view_on_missing_source_is_an_error() {
        let engine = InMemorySqlEngine::open().unwrap();
        let err = engine.create_view("v", "does_not_exist").unwrap_err();
        assert!(!matches!(err, SqlQueryError::InvalidIdentifier(_)));
    }

    /// #1799: the engine itself must refuse anything that is not a read, so a
    /// statement the REST pre-check misses (e.g. an INSERT behind a `WITH`
    /// prefix) cannot modify the database.
    #[test]
    fn execute_select_refuses_writes_ddl_pragma_and_attach() {
        let mut engine = InMemorySqlEngine::open().unwrap();
        engine
            .create_table("t", &schema(&[("n", ColumnFhirType::Integer)]))
            .unwrap();

        for (sql, keyword) in [
            ("WITH c AS (SELECT 1) INSERT INTO t SELECT 1", "INSERT"),
            ("INSERT INTO t VALUES (1)", "INSERT"),
            ("UPDATE t SET n = 2", "UPDATE"),
            ("DELETE FROM t", "DELETE"),
            ("PRAGMA user_version = 1", "PRAGMA"),
            ("ATTACH DATABASE ':memory:' AS other", "ATTACH"),
            ("CREATE TABLE u (a INTEGER)", "CREATE"),
            ("DROP TABLE t", "DROP"),
            ("CREATE TEMP TABLE tt (a INTEGER)", "CREATE"),
            ("CREATE VIEW v AS SELECT n FROM t", "CREATE"),
            ("CREATE INDEX i ON t (n)", "CREATE"),
            ("ALTER TABLE t ADD COLUMN m INTEGER", "non-SELECT"),
            ("BEGIN", "non-SELECT"),
            ("SAVEPOINT sp", "non-SELECT"),
            ("DETACH DATABASE other", "DETACH"),
            ("SELECT * FROM pragma_table_info('t')", "PRAGMA"),
            ("VACUUM", "non-SELECT"),
        ] {
            let expected =
                format!("only SELECT queries are allowed; {keyword} statements are not permitted");
            let err = engine
                .execute_select(sql, &[], 10)
                .err()
                .unwrap_or_else(|| panic!("{sql}: expected NotSelect, but the statement ran"));
            let SqlQueryError::NotSelect(message) = &err else {
                panic!("{sql}: expected NotSelect, got {err}")
            };
            assert_eq!(message, &expected, "{sql}");
            assert_eq!(err.to_string(), expected, "{sql}");
        }

        // Nothing took effect: t still exists, is empty and kept its one column
        // (the ALTER did not run), and no u, v, i or tt was created.
        let mut count = |sql: &str| {
            let result = engine.execute_select(sql, &[], 10).unwrap();
            result.rows[0][0].clone()
        };
        assert_eq!(
            count("SELECT COUNT(*) FROM t"),
            Some(Value::Number(0.into()))
        );
        assert_eq!(
            count("SELECT COUNT(*) FROM sqlite_master WHERE name IN ('u','v','i')"),
            Some(Value::Number(0.into()))
        );
        assert_eq!(
            count("SELECT COUNT(*) FROM sqlite_temp_master WHERE name = 'tt'"),
            Some(Value::Number(0.into()))
        );
        assert_eq!(
            engine
                .execute_select("SELECT * FROM t", &[], 10)
                .unwrap()
                .columns
                .len(),
            1
        );
    }

    /// `fts3_tokenizer` returns a server-internal pointer, with its argument
    /// literal or bound, and is refused whatever its case.
    #[test]
    fn execute_select_refuses_fts3_tokenizer() {
        let mut engine = InMemorySqlEngine::open().unwrap();
        for sql in [
            "SELECT fts3_tokenizer('simple')",
            "SELECT FTS3_Tokenizer('porter')",
            "SELECT length(fts3_tokenizer('simple'))",
        ] {
            match engine.execute_select(sql, &[], 10) {
                Err(SqlQueryError::NotSelect(message)) => assert_eq!(
                    message, "the SQL function fts3_tokenizer() is not permitted",
                    "{sql}"
                ),
                Err(other) => panic!("{sql}: expected NotSelect, got {other}"),
                Ok(_) => panic!("{sql}: expected NotSelect, but the query ran"),
            }
        }
        let bound = [BoundParam {
            name: "t".to_string(),
            value: rusqlite::types::Value::Text("simple".to_string()),
            fhir_type: "string".to_string(),
        }];
        assert!(matches!(
            engine.execute_select("SELECT fts3_tokenizer(:t)", &bound, 10),
            Err(SqlQueryError::NotSelect(_))
        ));
        assert!(engine.execute_select("SELECT upper('ok')", &[], 10).is_ok());
    }

    /// `VACUUM INTO` has no authorizer action and would write a file on the
    /// server; the `sqlite3_stmt_readonly` check must refuse it.
    #[test]
    fn execute_select_refuses_vacuum_into() {
        let mut engine = InMemorySqlEngine::open().unwrap();
        engine
            .create_table("t", &schema(&[("n", ColumnFhirType::Integer)]))
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("copy.db");
        let sql = format!("VACUUM INTO '{}'", target.display());

        let err = engine.execute_select(&sql, &[], 10).err();
        assert!(
            matches!(
                &err,
                Some(SqlQueryError::NotSelect(m))
                    if m == "only SELECT queries are allowed; non-SELECT statements are not permitted"
            ),
            "{err:?}"
        );
        assert!(!target.exists());
    }

    /// A function is callable only when it is on the server's list: the ones
    /// that name the build, report on the connection or belong to the
    /// full-text and R-tree modules are refused by name, whatever their case
    /// and wherever in the statement they are called.
    #[test]
    fn execute_select_refuses_functions_outside_the_list() {
        let mut engine = InMemorySqlEngine::open().unwrap();
        engine
            .create_table("t", &schema(&[("n", ColumnFhirType::Integer)]))
            .unwrap();
        for (sql, name) in [
            ("SELECT sqlite_version()", "sqlite_version"),
            ("SELECT SQLITE_VERSION()", "sqlite_version"),
            ("SELECT sqlite_source_id()", "sqlite_source_id"),
            (
                "SELECT sqlite_compileoption_get(0)",
                "sqlite_compileoption_get",
            ),
            (
                "SELECT sqlite_compileoption_used('ENABLE_FTS5')",
                "sqlite_compileoption_used",
            ),
            ("SELECT changes()", "changes"),
            ("SELECT total_changes()", "total_changes"),
            ("SELECT last_insert_rowid()", "last_insert_rowid"),
            (
                "SELECT n FROM t ORDER BY sqlite_version()",
                "sqlite_version",
            ),
            (
                "SELECT COUNT(*) FILTER (WHERE sqlite_version() IS NULL) FROM t",
                "sqlite_version",
            ),
            (
                "WITH c AS (SELECT sqlite_version() AS v) SELECT v FROM c",
                "sqlite_version",
            ),
        ] {
            match engine.execute_select(sql, &[], 10) {
                Err(SqlQueryError::NotSelect(message)) => assert_eq!(
                    message,
                    format!("the SQL function {name}() is not permitted"),
                    "{sql}"
                ),
                Err(other) => panic!("{sql}: expected NotSelect, got {other}"),
                Ok(_) => panic!("{sql}: expected NotSelect, but the query ran"),
            }
        }
        // A function SQLite does not have is still SQLite's own error.
        assert!(matches!(
            engine.execute_select("SELECT a_function_added_later(1)", &[], 10),
            Err(SqlQueryError::Sqlite(_))
        ));
    }

    /// Guards against a function list that is too short: the scalar,
    /// aggregate, window, date and JSON functions, and the operators SQLite
    /// runs as functions, must still run.
    #[tokio::test]
    async fn execute_select_still_runs_the_listed_functions() {
        let engine = InMemorySqlEngine::open().unwrap();
        let s = schema(&[
            ("n", ColumnFhirType::Integer),
            ("code", ColumnFhirType::String("string".to_string())),
        ]);
        engine.create_table("t", &s).unwrap();
        let rows = stream::iter((1..=3).map(|i| Ok(json!({"n": i, "code": format!("c-{i}")}))));
        let (mut engine, _) = engine
            .insert_rows("t", &s, Box::pin(rows), 100)
            .await
            .unwrap();

        for sql in [
            "SELECT lower(code), upper(code), length(code), substr(code, 1, 1), trim(code), \
             replace(code, '-', ''), instr(code, '-'), printf('%03d', n), quote(code), hex(code) FROM t",
            "SELECT COUNT(*), sum(n), total(n), avg(n), min(n), max(n), group_concat(code, ','), \
             round(avg(n), 1) FROM t",
            "SELECT row_number() OVER (ORDER BY n), rank() OVER (ORDER BY n), lag(n) OVER (ORDER BY n), \
             first_value(n) OVER (ORDER BY n), sum(n) OVER () FROM t",
            "SELECT date('2024-01-02'), datetime('2024-01-02T03:04:05'), strftime('%Y', '2024-01-02'), \
             julianday('2024-01-02'), CURRENT_TIMESTAMP, CURRENT_DATE, CURRENT_TIME",
            "SELECT coalesce(n, 0), ifnull(n, 0), nullif(n, 0), iif(n > 1, 'a', 'b'), typeof(n), \
             abs(n), CAST(n AS TEXT), max(n, 2), min(n, 2), random() IS NOT NULL FROM t",
            "SELECT json_extract('{\"a\": [1, 2]}', '$.a[0]'), json_array_length('[1, 2]'), \
             json_type('[1]'), json_valid('[1]'), json_object('n', n), json_array(n, code), \
             json_quote(code), '{\"a\": 1}' -> '$.a', '{\"a\": 1}' ->> '$.a' FROM t",
            "SELECT json_group_array(n), json_group_object(code, n) FROM t",
            "SELECT j.value FROM json_each('[1, 2]') AS j",
            "SELECT k.fullkey FROM json_tree('{\"a\": [1]}') AS k",
            "SELECT n FROM t WHERE code LIKE 'c-%' AND code GLOB 'c-*' AND code LIKE 'c!-%' ESCAPE '!'",
        ] {
            let result = engine
                .execute_select(sql, &[], 10)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
            assert!(!result.rows.is_empty(), "{sql}");
        }
    }

    /// Pins that a trailing write never runs (rusqlite drops the tail).
    #[test]
    fn execute_select_never_runs_a_trailing_statement() {
        let mut engine = InMemorySqlEngine::open().unwrap();
        engine
            .create_table("t", &schema(&[("n", ColumnFhirType::Integer)]))
            .unwrap();

        let _ = engine.execute_select("SELECT 1; INSERT INTO t VALUES (1)", &[], 10);

        let result = engine
            .execute_select("SELECT COUNT(*) FROM t", &[], 10)
            .unwrap();
        assert_eq!(result.rows[0][0], Some(Value::Number(0.into())));
    }

    /// Guards against an allow-list that is too narrow: ordinary reads, CTEs,
    /// recursive CTEs, subqueries and table-valued functions must still run.
    #[tokio::test]
    async fn execute_select_still_runs_read_only_queries() {
        let engine = InMemorySqlEngine::open().unwrap();
        let s = schema(&[("n", ColumnFhirType::Integer)]);
        engine.create_table("t", &s).unwrap();
        let rows = stream::iter((1..=3).map(|i| Ok(json!({"n": i}))));
        let (mut engine, _) = engine
            .insert_rows("t", &s, Box::pin(rows), 100)
            .await
            .unwrap();

        for (sql, expected) in [
            (
                "WITH c AS (SELECT n FROM t WHERE n > 1) SELECT COUNT(*) FROM c",
                2,
            ),
            (
                "SELECT COUNT(*) FROM t WHERE n IN (SELECT MAX(n) FROM t) \
                 AND EXISTS (SELECT 1 FROM (SELECT n FROM t) s)",
                1,
            ),
            (
                "WITH RECURSIVE r(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM r WHERE i < 5) \
                 SELECT COUNT(*) FROM r",
                5,
            ),
            ("SELECT COUNT(*) FROM json_each('[1, 2, 3, 4]')", 4),
        ] {
            let result = engine
                .execute_select(sql, &[], 10)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
            assert_eq!(result.rows.len(), 1, "{sql}");
            assert_eq!(
                result.rows[0][0],
                Some(Value::Number(expected.into())),
                "{sql}"
            );
        }

        let sql = "SELECT n FROM t UNION ALL SELECT n FROM t";
        let result = engine
            .execute_select(sql, &[], 10)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(result.rows.len(), 6, "{sql}");
    }

    /// The authorizer is scoped to `execute_select`: the engine's own setup
    /// statements keep working after a refused query.
    #[tokio::test]
    async fn engine_setup_still_runs_after_a_refused_query() {
        let mut engine = InMemorySqlEngine::open().unwrap();
        let s = schema(&[("n", ColumnFhirType::Integer)]);
        engine.create_table("t", &s).unwrap();

        let refused = engine.execute_select("INSERT INTO t VALUES (1)", &[], 10);
        assert!(matches!(refused.err(), Some(SqlQueryError::NotSelect(_))));

        engine.create_table("u", &s).unwrap();
        let rows = stream::iter((1..=2).map(|i| Ok(json!({"n": i}))));
        let (mut engine, inserted) = engine
            .insert_rows("t", &s, Box::pin(rows), 100)
            .await
            .unwrap();
        assert_eq!(inserted, 2);
        engine.create_view("v", "t").unwrap();

        let result = engine
            .execute_select("SELECT COUNT(*) FROM v", &[], 10)
            .unwrap();
        assert_eq!(result.rows[0][0], Some(Value::Number(2.into())));
    }

    #[tokio::test]
    async fn execute_select_max_rows_zero_returns_columns_without_stepping() {
        let engine = InMemorySqlEngine::open().unwrap();
        let s = schema(&[("n", ColumnFhirType::Integer)]);
        engine.create_table("t", &s).unwrap();
        let rows = stream::iter((1..=5).map(|i| Ok(json!({"n": i}))));
        let (mut engine, _) = engine
            .insert_rows("t", &s, Box::pin(rows), 100)
            .await
            .unwrap();

        let result = engine
            .execute_select("SELECT n, n + 1 AS next_n FROM t ORDER BY n", &[], 0)
            .unwrap();
        assert_eq!(result.columns, vec!["n", "next_n"]);
        assert!(result.rows.is_empty());

        // Each query fails with a malformed-JSON error on the exact row just
        // past `max_rows` (row 1 for `max_rows = 0`, row 4 for `max_rows = 3`),
        // proving `read_query_result` never steps past the cap.
        let zero = engine
            .execute_select(
                "WITH RECURSIVE r(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM r) \
                 SELECT CASE WHEN i = 1 THEN json('invalid') ELSE i END AS i FROM r",
                &[],
                0,
            )
            .unwrap();
        assert_eq!(zero.columns, vec!["i"]);
        assert!(zero.rows.is_empty());

        let three = engine
            .execute_select(
                "WITH RECURSIVE r(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM r) \
                 SELECT CASE WHEN i = 4 THEN json('invalid') ELSE i END AS i FROM r",
                &[],
                3,
            )
            .unwrap();
        assert_eq!(three.columns, vec!["i"]);
        assert_eq!(
            three.rows,
            vec![
                vec![Some(json!(1))],
                vec![Some(json!(2))],
                vec![Some(json!(3))],
            ]
        );
    }
}

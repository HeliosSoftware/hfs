//! `$sql-run` peek-by-slice support: RFC 7240 `Prefer` parsing, the adaptive
//! id-page loop, and RFC 8941 `X-HFS-Peek` receipt serialization.
//!
//! A peek bounds what the backend reads rather than only what it returns: the
//! handler walks live resource pages via [`SofRunner::peek_page_bound`] and
//! runs the unchanged ViewDefinition over each page via [`ViewFilters::slice`]
//! (`256`, `1024`, `4096`, … ×4) until it holds `_limit + 1` rows, reaches the
//! resource cap `S`, exhausts the type, or runs out of its entry-anchored time
//! budget (leaving a 250 ms reserve for formatting).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderName, HeaderValue, header};
use futures::StreamExt;
use helios_fhir::FhirVersion;
use helios_persistence::core::sof_runner::{
    CohortSource, PageBound, PeekOrder, SofError, SofRunner, ViewFilters, ViewSlice,
};
use helios_persistence::tenant::TenantContext;
use helios_sof::sqlquery::{
    BoundParam, ColumnFhirType, NativeDialect, QueryResult, SqlQueryError, TableSchema,
    classify_query_shape_with_weights,
};
use serde_json::Value;

use super::graph::{ExecLimits, GraphPlan, LeafSlices, PlanNode, execute_plan_counting};
use crate::config::ServerConfig;
use crate::error::RestError;

/// Default `_limit` when `Prefer: peek` is active and the caller omits `_limit`.
pub const PEEK_DEFAULT_LIMIT: usize = 100;

/// Maximum `_limit` permitted when `Prefer: peek` is active.
pub const PEEK_MAX_LIMIT: usize = 1000;

/// Default cohort size `K` when `Prefer: peek` uses a server-picked cohort and
/// `patients=K` is omitted.
pub const PEEK_DEFAULT_PATIENTS: usize = 50;

/// Default size of the first resource page in the adaptive peek loop.
pub const DEFAULT_FIRST_PAGE_SIZE: usize = 256;

/// Factor by which page size grows after each completed page (`256 -> 1024 -> 4096 -> ...`).
pub const PAGE_GROWTH_FACTOR: usize = 4;

/// Time reserved at the end of the effective `wait` budget so buffered
/// formatting and HTTP serialization finish ahead of `HFS_REQUEST_TIMEOUT`.
pub const FORMAT_RESERVE: Duration = Duration::from_millis(250);

/// CapabilityStatement extension URL advertising supported `$sql-run` peek bases.
pub const SOF_PEEK_EXTENSION_URL: &str = "http://helios.software/fhir/StructureDefinition/sof-peek";

/// Response header name for the RFC 8941 peek receipt dictionary.
pub const X_HFS_PEEK_HEADER: HeaderName = HeaderName::from_static("x-hfs-peek");

/// Response header name for RFC 7240 applied preferences.
pub const PREFERENCE_APPLIED_HEADER: HeaderName = HeaderName::from_static("preference-applied");

/// Runtime peek configuration derived from [`ServerConfig`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeekSettings {
    /// Whether `Prefer: peek` is enabled on this server.
    pub enabled: bool,
    /// Default peek wall-clock budget in seconds when `wait` is omitted.
    pub default_wait_secs: u64,
    /// Maximum peek wall-clock budget in seconds.
    pub max_wait_secs: u64,
    /// Maximum live resources read per relation before `stop=scan`.
    pub max_resources: usize,
    /// Maximum `patients=K` parameter accepted on `Prefer: peek`.
    pub max_patients: usize,
    /// Size of the first page in the adaptive peek loop.
    pub first_page_size: usize,
}

impl PeekSettings {
    /// Builds [`PeekSettings`] from [`ServerConfig`].
    pub fn from_config(config: &ServerConfig) -> Self {
        Self {
            enabled: config.sof_peek_enabled,
            default_wait_secs: config.sof_peek_default_wait_secs,
            max_wait_secs: config.sof_peek_max_wait_secs,
            max_resources: config.sof_peek_max_resources,
            max_patients: config.sof_peek_max_patients,
            first_page_size: config
                .sof_peek_first_page_size
                .unwrap_or(DEFAULT_FIRST_PAGE_SIZE)
                .max(1),
        }
    }
}

/// Requested peek slice mode from `Prefer: peek[=auto|prefix|cohort]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeekMode {
    /// Server picks the slice strategy (`Prefer: peek` or `peek=auto`).
    Auto,
    /// Prefix slice in backend slice order (`Prefer: peek=prefix`).
    Prefix,
    /// Patient-cohort slice (`Prefer: peek=cohort`).
    Cohort,
}

impl PeekMode {
    /// Lowercase wire token for this mode.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Prefix => "prefix",
            Self::Cohort => "cohort",
        }
    }
}

/// Parsed, validated peek preference for one `$sql-run` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeekRequest {
    /// Requested slice mode.
    pub mode: PeekMode,
    /// Optional validated `patients=K` parameter.
    pub patients: Option<usize>,
    /// Effective wall-clock budget in seconds after clamping.
    pub effective_wait_secs: u64,
    /// Whether `Prefer: handling=strict` was requested.
    pub strict: bool,
}

/// Pre-run peek audit details recorded on the `$sql-run` `AuditEvent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeekAuditDetails {
    /// Requested peek basis token (`auto`, `prefix`, or `cohort`).
    pub basis_requested: &'static str,
    /// Effective wait budget in seconds.
    pub wait_secs: u64,
    /// Requested `patients=K` cohort size when supplied (or applied via
    /// server-picked cohort).
    pub patients_requested: Option<usize>,
}

impl PeekRequest {
    /// Parses all `Prefer` header lines per RFC 7240.
    ///
    /// Returns `Ok(None)` when peek is disabled, when `request_timeout_secs < 2`
    /// (too short to leave a 1 s floor below the request timeout), or when no
    /// `peek` preference is present (`wait` alone is ignored).
    pub fn from_headers(
        headers: &HeaderMap,
        settings: &PeekSettings,
        request_timeout_secs: u64,
    ) -> Result<Option<Self>, RestError> {
        if !settings.enabled || request_timeout_secs < 2 {
            return Ok(None);
        }

        let prefs = parse_prefer_headers(headers);

        // RFC 7240 §2: when a preference is specified more than once, only the
        // first occurrence is used.
        let mut peek_pref: Option<&ParsedPreference> = None;
        let mut wait_pref: Option<&ParsedPreference> = None;
        let mut handling_pref: Option<&ParsedPreference> = None;

        for pref in &prefs {
            if peek_pref.is_none() && pref.name.eq_ignore_ascii_case("peek") {
                peek_pref = Some(pref);
            } else if wait_pref.is_none() && pref.name.eq_ignore_ascii_case("wait") {
                wait_pref = Some(pref);
            } else if handling_pref.is_none() && pref.name.eq_ignore_ascii_case("handling") {
                handling_pref = Some(pref);
            }
        }

        let Some(peek_pref) = peek_pref else {
            return Ok(None);
        };

        let mode = match peek_pref.value.as_deref() {
            None => PeekMode::Auto,
            Some(v) if v.eq_ignore_ascii_case("auto") => PeekMode::Auto,
            Some(v) if v.eq_ignore_ascii_case("prefix") => PeekMode::Prefix,
            Some(v) if v.eq_ignore_ascii_case("cohort") => PeekMode::Cohort,
            Some(other) => {
                return Err(RestError::BadRequest {
                    message: format!(
                        "unsupported Prefer peek value '{other}'; expected auto, prefix, or cohort"
                    ),
                });
            }
        };

        let mut patients: Option<usize> = None;
        for (k, v) in &peek_pref.params {
            if k.eq_ignore_ascii_case("patients") {
                let raw = v.as_deref().ok_or_else(|| RestError::BadRequest {
                    message: format!(
                        "Prefer peek 'patients' parameter must be an integer between 1 and {}",
                        settings.max_patients
                    ),
                })?;
                let parsed: usize = raw.parse().map_err(|_| RestError::BadRequest {
                    message: format!(
                        "invalid Prefer peek 'patients' value '{raw}'; must be an integer between 1 and {}",
                        settings.max_patients
                    ),
                })?;
                if parsed == 0 || parsed > settings.max_patients {
                    return Err(RestError::BadRequest {
                        message: format!(
                            "Prefer peek 'patients' value {parsed} out of range; must be between 1 and {}",
                            settings.max_patients
                        ),
                    });
                }
                patients = Some(parsed);
                // First occurrence wins for repeated parameters as well.
                break;
            }
        }

        let requested_wait = match wait_pref {
            None => settings.default_wait_secs,
            Some(wp) => {
                let raw = wp.value.as_deref().ok_or_else(|| RestError::BadRequest {
                    message: "Prefer 'wait' must be a positive integer number of seconds"
                        .to_string(),
                })?;
                let parsed: u64 = raw.parse().map_err(|_| RestError::BadRequest {
                    message: format!(
                        "invalid Prefer 'wait' value '{raw}'; must be a positive integer number of seconds"
                    ),
                })?;
                if parsed == 0 {
                    return Err(RestError::BadRequest {
                        message: "Prefer 'wait' must be at least 1 second".to_string(),
                    });
                }
                parsed
            }
        };

        // `validate()` refuses a larger `HFS_SOF_PEEK_MAX_WAIT_SECS` at
        // startup; the bound is applied here as well so that no settings
        // value can make a deadline (`Instant + wait`) overflow.
        let max_allowed = settings
            .max_wait_secs
            .min(request_timeout_secs.saturating_sub(1))
            .clamp(1, crate::config::SOF_PEEK_MAX_WAIT_SECS_LIMIT);
        let effective_wait_secs = requested_wait.min(max_allowed).max(1);

        let strict = handling_pref
            .and_then(|hp| hp.value.as_deref())
            .is_some_and(|v| v.eq_ignore_ascii_case("strict"));

        Ok(Some(Self {
            mode,
            patients,
            effective_wait_secs,
            strict,
        }))
    }

    /// Returns the pre-run peek details to attach to the `$sql-run` `AuditEvent`.
    ///
    /// `patients_requested` stays `None` by default; the SQL Query handler sets
    /// it to the clamped applied `K` only when a server-picked cohort is
    /// actually applied.
    pub fn audit_details(&self) -> PeekAuditDetails {
        PeekAuditDetails {
            basis_requested: self.mode.as_str(),
            wait_secs: self.effective_wait_secs,
            patients_requested: None,
        }
    }
}

/// Returns `true` when any `Prefer` header line carries a `peek` preference
/// (case-insensitive), with a valid value or not. Used by `$sql-export` to
/// refuse peek requests with 400 when peek is enabled, and by `$sql-run` to
/// mark every response to such a request `Cache-Control: no-store`.
pub fn has_peek_preference(headers: &HeaderMap) -> bool {
    parse_prefer_headers(headers)
        .iter()
        .any(|p| p.name.eq_ignore_ascii_case("peek"))
}

/// Validates and defaults `_limit` under `Prefer: peek` (`1..=1000`, default `100`).
pub fn validate_peek_limit(limit: Option<usize>) -> Result<usize, RestError> {
    validate_peek_limit_raw(limit.map(|n| n as i128))
}

/// Extracts the raw `_limit` value from a FHIR `Parameters` body (if any)
/// before any integer narrowing or defaulting, for strict peek validation.
pub fn extract_raw_body_limit(body: &Value) -> Result<Option<i128>, RestError> {
    if body.get("resourceType").and_then(Value::as_str) != Some("Parameters") {
        return Ok(None);
    }
    let Some(entries) = body.get("parameter").and_then(Value::as_array) else {
        return Ok(None);
    };
    for p in entries {
        if p.get("name").and_then(Value::as_str) != Some("_limit") {
            continue;
        }
        let val = p
            .get("valueInteger")
            .or_else(|| p.get("valuePositiveInt"))
            .or_else(|| p.get("valueUnsignedInt"));
        let Some(val) = val else {
            return Err(RestError::BadRequest {
                message: format!(
                    "_limit must be an integer between 1 and {PEEK_MAX_LIMIT} under Prefer: peek"
                ),
            });
        };
        if let Some(n) = val.as_i64() {
            return Ok(Some(i128::from(n)));
        }
        if let Some(n) = val.as_u64() {
            return Ok(Some(i128::from(n)));
        }
        return Err(RestError::BadRequest {
            message: format!(
                "_limit value {val} is out of range under Prefer: peek; must be between 1 and {PEEK_MAX_LIMIT}"
            ),
        });
    }
    Ok(None)
}

/// Validates and defaults a raw caller `_limit` under `Prefer: peek`
/// (`1..=1000`, default `100`), rejecting negative, zero, and out-of-range
/// values (including values exceeding `u32::MAX`) before any integer narrowing.
pub fn validate_peek_limit_raw(limit: Option<i128>) -> Result<usize, RestError> {
    match limit {
        None => Ok(PEEK_DEFAULT_LIMIT),
        Some(n) if (1..=PEEK_MAX_LIMIT as i128).contains(&n) => Ok(n as usize),
        Some(n) => Err(RestError::BadRequest {
            message: format!(
                "_limit value {n} is out of range under Prefer: peek; must be between 1 and {PEEK_MAX_LIMIT}"
            ),
        }),
    }
}

/// Why the peek loop stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// Every live resource of the type was read and no row was cut by `_limit`.
    End,
    /// The `(_limit + 1)`-th row was observed.
    Rows,
    /// `HFS_SOF_PEEK_MAX_RESOURCES` resources were read and more remain.
    Scan,
    /// The entry-anchored time budget (minus format reserve) elapsed.
    Time,
}

impl StopReason {
    /// RFC 8941 token representing this stop reason.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::End => "end",
            Self::Rows => "rows",
            Self::Scan => "scan",
            Self::Time => "time",
        }
    }
}

/// What slice of the type the peek saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeekBasis {
    /// Every live resource of the type was included in the read pages.
    All,
    /// Only a prefix of the type in slice order was read.
    Prefix,
    /// Resources belonging to a bounded patient cohort were read.
    Cohort,
}

impl PeekBasis {
    /// RFC 8941 token representing this basis.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Prefix => "prefix",
            Self::Cohort => "cohort",
        }
    }
}

/// Applied peek strategy echoed in `Preference-Applied: peek=<strategy>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppliedPeekMode {
    /// Prefix slice in backend slice order.
    Prefix,
    /// Patient-cohort slice.
    Cohort,
}

impl AppliedPeekMode {
    /// Lowercase wire token for `Preference-Applied`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prefix => "prefix",
            Self::Cohort => "cohort",
        }
    }
}

/// Optional `joins` warning token on `X-HFS-Peek` for multi-relation queries
/// whose inputs were not read in full or aligned by cohort.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeekJoins {
    /// Multi-relation prefix slices were taken independently per relation.
    Unaligned,
}

impl PeekJoins {
    /// RFC 8941 token representing this joins flag.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unaligned => "unaligned",
        }
    }
}

/// How far the returned rows represent the full answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeekFidelity {
    /// Rows match the full answer (possibly cut at `_limit`).
    Exact,
    /// Every returned row is real, but other rows may remain unread.
    Subset,
    /// Aggregates, non-monotone operators, volatile functions, or `resolve()`
    /// leaves over a bounded slice may differ from the full answer.
    Estimate,
}

impl PeekFidelity {
    /// RFC 8941 token representing this fidelity.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Subset => "subset",
            Self::Estimate => "estimate",
        }
    }
}

/// Inputs to [`PeekReceipt::compute_library`] for SQL Query / SQL View peeks.
#[derive(Debug, Clone, Copy)]
pub struct LibraryReceiptInput {
    /// True iff every leaf ViewDefinition in the plan was exhausted (`!has_more`).
    pub all_leaves_whole: bool,
    /// Why execution stopped.
    pub stop: StopReason,
    /// True iff the subject SQL and every SQL View node are monotone.
    pub monotone: bool,
    /// True iff any SQL in the plan calls a volatile function.
    pub volatile: bool,
    /// True iff any leaf ViewDefinition uses `resolve()`.
    pub uses_resolve: bool,
    /// True iff the plan contains a `SqlView` node running on the embedded
    /// SQLite engine, where materialized SQL View column types depend on the
    /// slice (forces `fidelity=estimate` whenever `basis != all`).
    pub embedded_sql_view: bool,
    /// True iff the plan's SQL reads two or more relation uses.
    pub multi_relation: bool,
    /// Applied peek strategy for `Preference-Applied`.
    pub applied_mode: AppliedPeekMode,
    /// Number of rows returned.
    pub rows: usize,
    /// Total resources covered by completed leaf slices.
    pub resources: usize,
    /// Server-side elapsed time in milliseconds.
    pub elapsed_ms: u64,
    /// Effective wait budget in seconds.
    pub effective_wait_secs: u64,
}

/// Inputs to [`PeekReceipt::compute_cohort`] for SQL Query / SQL View cohort peeks.
#[derive(Debug, Clone, Copy)]
pub struct CohortReceiptInput {
    /// Cohort patient count actually used (`K'`).
    pub patients: usize,
    /// True iff the cohort came from caller `patient`/`group` filters (not
    /// server-picked `FirstK`).
    pub caller_picked: bool,
    /// True iff a caller Group/patient list was truncated to
    /// `HFS_SOF_PEEK_MAX_PATIENTS`.
    pub cohort_truncated: bool,
    /// True iff any leaf hit its resource cap `min(S, max_slice_page)` (or
    /// `HFS_SOF_SQLQUERY_MAX_SOURCE_ROWS_PER_VD`).
    pub any_leaf_capped: bool,
    /// True iff any non-compartment leaf was prefix-sliced under a
    /// server-picked cohort.
    pub has_prefix_non_compartment: bool,
    /// Why execution stopped.
    pub stop: StopReason,
    /// True iff the subject SQL and every SQL View node are monotone.
    pub monotone: bool,
    /// True iff any SQL in the plan calls a volatile function.
    pub volatile: bool,
    /// True iff any leaf ViewDefinition uses `resolve()`.
    pub uses_resolve: bool,
    /// True iff the plan contains a `SqlView` node running on the embedded
    /// SQLite engine.
    pub embedded_sql_view: bool,
    /// True iff the plan's SQL reads two or more relation uses.
    pub multi_relation: bool,
    /// Number of rows returned.
    pub rows: usize,
    /// Total resources covered by leaf slices.
    pub resources: usize,
    /// Server-side elapsed time in milliseconds.
    pub elapsed_ms: u64,
    /// Effective wait budget in seconds.
    pub effective_wait_secs: u64,
}

/// Machine-readable receipt emitted on `X-HFS-Peek` and `Preference-Applied`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeekReceipt {
    /// True iff the returned multiset equals the full run under the same
    /// caller filters.
    pub complete: bool,
    /// Why the peek loop stopped.
    pub stop: StopReason,
    /// What slice of the type was read.
    pub basis: PeekBasis,
    /// How closely the rows represent the full answer.
    pub fidelity: PeekFidelity,
    /// Optional `joins=unaligned` marker for multi-relation peeks when inputs
    /// were not read in full or aligned by cohort.
    pub joins: Option<PeekJoins>,
    /// Optional `patients=K'` cohort size (present iff `basis == Cohort`).
    pub patients: Option<usize>,
    /// Applied peek strategy echoed in `Preference-Applied`.
    pub applied_mode: AppliedPeekMode,
    /// Number of rows returned.
    pub rows: usize,
    /// Live resources covered by completed pages/slices.
    pub resources: usize,
    /// Server-side elapsed time in milliseconds.
    pub elapsed_ms: u64,
    /// Effective wait budget in seconds applied to the request.
    pub effective_wait_secs: u64,
}

impl PeekReceipt {
    /// Computes the receipt for a single-ViewDefinition peek from whether the
    /// end-of-type page was reached and why the loop stopped.
    ///
    /// `basis=all` holds only when the end-of-type page was drained (`End`) or
    /// cut by the row cap (`Rows`). `Scan` and `Time` always yield
    /// `basis=prefix, fidelity=subset, complete=?0`.
    pub fn compute(
        end_reached: bool,
        stop: StopReason,
        rows: usize,
        resources: usize,
        elapsed_ms: u64,
        effective_wait_secs: u64,
    ) -> Self {
        let basis = match (end_reached, stop) {
            (true, StopReason::End | StopReason::Rows) => PeekBasis::All,
            _ => PeekBasis::Prefix,
        };
        let fidelity = match basis {
            PeekBasis::All => PeekFidelity::Exact,
            PeekBasis::Prefix | PeekBasis::Cohort => PeekFidelity::Subset,
        };
        let complete = basis == PeekBasis::All && stop == StopReason::End;
        debug_assert!(!complete || fidelity == PeekFidelity::Exact);
        Self {
            complete,
            stop,
            basis,
            fidelity,
            joins: None,
            patients: None,
            applied_mode: AppliedPeekMode::Prefix,
            rows,
            resources,
            elapsed_ms,
            effective_wait_secs,
        }
    }

    /// Computes the receipt for a SQL Query / SQL View Library prefix peek:
    /// - `basis=all` iff every leaf is whole AND `stop ∈ {End, Rows}`; else `prefix`.
    /// - `fidelity=exact` iff `basis=all`, `!volatile`, and `!uses_resolve`;
    ///   else `subset` iff `monotone`, `!volatile`, `!uses_resolve`, and not an
    ///   embedded `SqlView` under a partial slice;
    ///   else `estimate`.
    /// - `complete=?1` iff `basis=all`, `stop=end`, `!volatile`, and `!uses_resolve`.
    /// - `joins=unaligned` whenever `basis != all` and `multi_relation`.
    pub fn compute_library(input: LibraryReceiptInput) -> Self {
        let basis = match (input.all_leaves_whole, input.stop) {
            (true, StopReason::End | StopReason::Rows) => PeekBasis::All,
            _ => PeekBasis::Prefix,
        };
        let fidelity = if basis == PeekBasis::All && !input.volatile && !input.uses_resolve {
            PeekFidelity::Exact
        } else if input.monotone
            && !input.volatile
            && !input.uses_resolve
            && !(basis != PeekBasis::All && input.embedded_sql_view)
        {
            PeekFidelity::Subset
        } else {
            PeekFidelity::Estimate
        };
        let complete = basis == PeekBasis::All
            && input.stop == StopReason::End
            && !input.volatile
            && !input.uses_resolve;
        debug_assert!(!complete || fidelity == PeekFidelity::Exact);
        let joins =
            (basis != PeekBasis::All && input.multi_relation).then_some(PeekJoins::Unaligned);
        Self {
            complete,
            stop: input.stop,
            basis,
            fidelity,
            joins,
            patients: None,
            applied_mode: input.applied_mode,
            rows: input.rows,
            resources: input.resources,
            elapsed_ms: input.elapsed_ms,
            effective_wait_secs: input.effective_wait_secs,
        }
    }

    /// Computes the receipt for a SQL Query / SQL View Library cohort peek:
    /// - `basis=cohort`, `patients=K'`, `Preference-Applied: peek=cohort`.
    /// - `complete=?1` iff `caller_picked`, `!cohort_truncated`,
    ///   `!any_leaf_capped`, `!volatile`, `!uses_resolve`, and `stop == End`.
    /// - `fidelity=exact` iff the full caller cohort ran without truncation or
    ///   leaf capping (`!partial_slice`), `stop ∈ {End, Rows}`, `!volatile`,
    ///   and `!uses_resolve` (preserving the invariant `complete=?1 ⇒
    ///   fidelity=exact` for every basis); else `subset` iff `monotone`,
    ///   `!volatile`, `!uses_resolve`, `!any_leaf_capped`, and not an embedded
    ///   `SqlView` under a partial slice; otherwise `estimate`.
    /// - `joins=unaligned` iff `multi_relation` and (`any_leaf_capped` or
    ///   `has_prefix_non_compartment`).
    pub fn compute_cohort(input: CohortReceiptInput) -> Self {
        let partial_slice = !input.caller_picked || input.cohort_truncated || input.any_leaf_capped;
        let complete = !partial_slice
            && !input.volatile
            && !input.uses_resolve
            && input.stop == StopReason::End;
        let fidelity = if !partial_slice
            && matches!(input.stop, StopReason::End | StopReason::Rows)
            && !input.volatile
            && !input.uses_resolve
        {
            PeekFidelity::Exact
        } else if input.monotone
            && !input.volatile
            && !input.uses_resolve
            && !input.any_leaf_capped
            && !(partial_slice && input.embedded_sql_view)
        {
            PeekFidelity::Subset
        } else {
            PeekFidelity::Estimate
        };
        debug_assert!(!complete || fidelity == PeekFidelity::Exact);
        let joins = (input.multi_relation
            && (input.any_leaf_capped || input.has_prefix_non_compartment))
            .then_some(PeekJoins::Unaligned);
        Self {
            complete,
            stop: input.stop,
            basis: PeekBasis::Cohort,
            fidelity,
            joins,
            patients: Some(input.patients),
            applied_mode: AppliedPeekMode::Cohort,
            rows: input.rows,
            resources: input.resources,
            elapsed_ms: input.elapsed_ms,
            effective_wait_secs: input.effective_wait_secs,
        }
    }

    /// Applies the `resolve()` receipt caveat for single-ViewDefinition peeks:
    /// keeps `basis` per reach while marking `fidelity = Subset` and
    /// `complete = false` because cross-page reference resolution on in-process
    /// runners can differ from a full run.
    pub fn with_resolve_caveat(mut self) -> Self {
        self.fidelity = PeekFidelity::Subset;
        self.complete = false;
        self
    }

    /// Serializes this receipt as an RFC 8941 Structured Fields Dictionary for
    /// the `X-HFS-Peek` response header.
    pub fn to_rfc8941(&self) -> String {
        let joins = self
            .joins
            .map(|j| format!(", joins={}", j.as_str()))
            .unwrap_or_default();
        let patients = self
            .patients
            .map(|k| format!(", patients={k}"))
            .unwrap_or_default();
        format!(
            "complete={}, stop={}, basis={}, fidelity={}{joins}{patients}, rows={}, resources={}, elapsed-ms={}",
            if self.complete { "?1" } else { "?0" },
            self.stop.as_str(),
            self.basis.as_str(),
            self.fidelity.as_str(),
            self.rows,
            self.resources,
            self.elapsed_ms,
        )
    }

    /// Value for the `Preference-Applied` response header.
    pub fn preference_applied_value(&self) -> String {
        format!(
            "peek={}, wait={}",
            self.applied_mode.as_str(),
            self.effective_wait_secs
        )
    }

    /// Inserts `Preference-Applied`, `X-HFS-Peek`, and `Cache-Control: no-store`.
    pub fn apply_headers(&self, headers: &mut HeaderMap) {
        if let Ok(val) = HeaderValue::from_str(&self.preference_applied_value()) {
            headers.insert(PREFERENCE_APPLIED_HEADER, val);
        }
        if let Ok(val) = HeaderValue::from_str(&self.to_rfc8941()) {
            headers.insert(X_HFS_PEEK_HEADER, val);
        }
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }

    /// Emits the structured `hfs::sof::peek` log line for this completed peek.
    pub fn log(&self) {
        tracing::info!(
            target: "hfs::sof::peek",
            basis = self.basis.as_str(),
            stop = self.stop.as_str(),
            rows = self.rows,
            resources = self.resources,
            elapsed_ms = self.elapsed_ms,
            "completed $sql-run peek"
        );
    }
}

/// Output of [`run_prefix_peek`]: the buffered rows and their receipt.
#[derive(Debug)]
pub struct PeekOutcome {
    /// Buffered output rows in slice order (at most `_limit`).
    pub rows: Vec<Value>,
    /// Computed receipt describing what was read and why the loop stopped.
    pub receipt: PeekReceipt,
}

/// Minimum budget given to the upfront empty-range validation call so an
/// invalid ViewDefinition still surfaces as 4xx even when request setup
/// consumed the wait budget.
const VALIDATION_MIN_BUDGET: Duration = Duration::from_millis(250);

/// Returns `true` when any FHIRPath expression field (`path`, `forEach`,
/// `forEachOrNull`, `repeat`, including `where[*].path`) in `view` contains
/// a `resolve(` call.
///
/// On in-process runners `resolve()` operates over chunk/page-local pools, so
/// slicing across page boundaries can change emitted rows. Peek receipts for
/// views using `resolve()` therefore keep `basis` per reach while reporting
/// `complete=?0` and `fidelity=subset`.
pub fn view_uses_resolve(view: &Value) -> bool {
    /// Conservative C3 check: treat any FHIRPath expression containing the
    /// substring `resolve` or a backtick (delimited identifier / Unicode
    /// escapes) anywhere as using `resolve()`, covering comments, whitespace,
    /// and escapes.
    fn calls_resolve(s: &str) -> bool {
        s.contains("resolve") || s.contains('`')
    }

    fn value_contains_resolve(v: &Value) -> bool {
        match v {
            Value::String(s) => calls_resolve(s),
            Value::Array(items) => items.iter().any(value_contains_resolve),
            _ => false,
        }
    }

    fn walk(v: &Value) -> bool {
        match v {
            Value::Object(map) => map.iter().any(|(k, val)| {
                if matches!(k.as_str(), "path" | "forEach" | "forEachOrNull" | "repeat")
                    && value_contains_resolve(val)
                {
                    return true;
                }
                walk(val)
            }),
            Value::Array(items) => items.iter().any(walk),
            _ => false,
        }
    }

    walk(view)
}

/// Executes a single-ViewDefinition prefix peek as an adaptive loop of
/// id-ordered slices (`first_page_size`, ×4, capped at `max_resources`).
///
/// The loop always validates/compiles the ViewDefinition first via an
/// empty-range `run_view` (budgeted at `max(remaining, 250 ms)`) so invalid or
/// uncompilable views still surface as 4xx even when setup used the wait
/// budget or the target type is empty. Every subsequent call runs within
/// `entry + effective_wait - FORMAT_RESERVE` via
/// [`SofRunner::with_statement_timeout`] and `tokio::time::timeout`. On
/// timeout, completed rows already received are returned with `stop=time`
/// (never 408/504).
#[allow(clippy::too_many_arguments)]
pub async fn run_prefix_peek(
    runner: &dyn SofRunner,
    tenant: &TenantContext,
    view_json: &Value,
    base_filters: &ViewFilters,
    limit: usize,
    entry: Instant,
    effective_wait_secs: u64,
    max_resources: usize,
    first_page_size: usize,
) -> Result<PeekOutcome, SofError> {
    let budget = Duration::from_secs(effective_wait_secs).saturating_sub(FORMAT_RESERVE);
    let deadline = entry + budget;
    let uses_resolve = view_uses_resolve(view_json);

    let finish = |rows: Vec<Value>, stop: StopReason, end_reached: bool, resources: usize| {
        let elapsed_ms = u64::try_from(entry.elapsed().as_millis()).unwrap_or(u64::MAX);
        let mut receipt = PeekReceipt::compute(
            end_reached,
            stop,
            rows.len(),
            resources,
            elapsed_ms,
            effective_wait_secs,
        );
        if uses_resolve {
            receipt = receipt.with_resolve_caveat();
        }
        PeekOutcome { rows, receipt }
    };

    // Always validate/compile the ViewDefinition before checking the deadline
    // or issuing `peek_page_bound`, using an empty slice and at least 250 ms,
    // so invalid views still surface as 4xx even when setup exhausted the wait
    // budget or the target type is empty.
    {
        let val_budget = remaining_until(deadline)
            .unwrap_or(Duration::ZERO)
            .max(VALIDATION_MIN_BUDGET);
        let val_deadline = Instant::now() + val_budget;
        let budgeted = runner.with_statement_timeout(val_budget);
        let active = budgeted.as_deref().unwrap_or(runner);
        let mut val_filters = base_filters.clone();
        val_filters.limit = Some(1);
        val_filters.slice = Some(ViewSlice::Range {
            after: String::new(),
            through: String::new(),
        });
        let mut stream = match tokio::time::timeout(
            val_budget,
            active.run_view(tenant, view_json.clone(), val_filters),
        )
        .await
        {
            Ok(Ok(s)) => s,
            Ok(Err(SofError::Timeout(_))) | Err(_) => {
                return Ok(finish(Vec::new(), StopReason::Time, false, 0));
            }
            Ok(Err(e)) => return Err(e),
        };
        loop {
            let Some(rem) = remaining_until(val_deadline) else {
                return Ok(finish(Vec::new(), StopReason::Time, false, 0));
            };
            match tokio::time::timeout(rem, stream.next()).await {
                Ok(Some(Ok(_))) => {}
                Ok(Some(Err(SofError::Timeout(_)))) | Err(_) => {
                    return Ok(finish(Vec::new(), StopReason::Time, false, 0));
                }
                Ok(Some(Err(e))) => return Err(e),
                Ok(None) => break,
            }
        }
    }

    // If setup (or upfront validation) already consumed the budget, answer 200
    // `stop=time, rows=0` without starting any data read.
    if remaining_until(deadline).is_none() {
        return Ok(finish(Vec::new(), StopReason::Time, false, 0));
    }

    let resource_type = view_json
        .get("resource")
        .and_then(Value::as_str)
        .unwrap_or("");
    if resource_type.is_empty() {
        return Ok(finish(Vec::new(), StopReason::End, true, 0));
    }

    let mut cursor = String::new();
    let max_page = runner.max_slice_page(view_json).map(|n| n.max(1));
    let mut page_size = first_page_size.max(1);
    if let Some(cap) = max_page {
        page_size = page_size.min(cap);
    }
    let mut resources_read: usize = 0;
    let mut rows: Vec<Value> = Vec::new();

    loop {
        let Some(remaining) = remaining_until(deadline) else {
            return Ok(finish(rows, StopReason::Time, false, resources_read));
        };

        let mut want = page_size.min(max_resources.saturating_sub(resources_read));
        if let Some(cap) = max_page {
            want = want.min(cap);
        }
        if want == 0 {
            return Ok(finish(rows, StopReason::Scan, false, resources_read));
        }

        let budgeted = runner.with_statement_timeout(remaining);
        let active = budgeted.as_deref().unwrap_or(runner);

        let bound = match tokio::time::timeout(
            remaining,
            active.peek_page_bound(tenant, resource_type, &cursor, want),
        )
        .await
        {
            Ok(Ok(b)) => b,
            Ok(Err(SofError::Timeout(_))) | Err(_) => {
                return Ok(finish(rows, StopReason::Time, false, resources_read));
            }
            Ok(Err(e)) => return Err(e),
        };

        let Some(through) = bound.through else {
            if bound.has_more {
                return Ok(finish(rows, StopReason::Scan, false, resources_read));
            }
            return Ok(finish(rows, StopReason::End, true, resources_read));
        };

        let Some(rem) = remaining_until(deadline) else {
            return Ok(finish(rows, StopReason::Time, false, resources_read));
        };
        let budgeted = runner.with_statement_timeout(rem);
        let active = budgeted.as_deref().unwrap_or(runner);

        let need = limit.saturating_add(1).saturating_sub(rows.len());
        let mut filters = base_filters.clone();
        filters.limit = Some(need);
        filters.slice = Some(ViewSlice::Range {
            after: cursor.clone(),
            through: through.clone(),
        });

        let mut stream =
            match tokio::time::timeout(rem, active.run_view(tenant, view_json.clone(), filters))
                .await
            {
                Ok(Ok(s)) => s,
                Ok(Err(SofError::Timeout(_))) | Err(_) => {
                    return Ok(finish(rows, StopReason::Time, false, resources_read));
                }
                Ok(Err(e)) => return Err(e),
            };

        let mut hit_row_cap = false;
        loop {
            let Some(rem) = remaining_until(deadline) else {
                return Ok(finish(rows, StopReason::Time, false, resources_read));
            };
            match tokio::time::timeout(rem, stream.next()).await {
                Ok(Some(Ok(row))) => {
                    if rows.len() >= limit {
                        hit_row_cap = true;
                        break;
                    }
                    rows.push(row);
                }
                Ok(Some(Err(SofError::Timeout(_)))) | Err(_) => {
                    return Ok(finish(rows, StopReason::Time, false, resources_read));
                }
                Ok(Some(Err(e))) => return Err(e),
                Ok(None) => break,
            }
        }
        drop(stream);

        resources_read = resources_read.saturating_add(bound.count);

        if hit_row_cap {
            return Ok(finish(
                rows,
                StopReason::Rows,
                !bound.has_more,
                resources_read,
            ));
        }

        if !bound.has_more {
            return Ok(finish(rows, StopReason::End, true, resources_read));
        }

        if resources_read >= max_resources {
            return Ok(finish(rows, StopReason::Scan, false, resources_read));
        }

        cursor = through;
        page_size = page_size.saturating_mul(PAGE_GROWTH_FACTOR);
    }
}

pub(super) fn remaining_until(deadline: Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
}

// ============================================================================
// Library (SQL Query / SQL View) prefix peek — RowWise loop & OneShot ladder
// ============================================================================

/// Plan-level classification derived from classifying every SQL View node and
/// the subject SQL against the resolved [`GraphPlan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LibraryPlanShape {
    pub row_wise: bool,
    pub monotone: bool,
    pub volatile: bool,
    pub uses_resolve: bool,
    pub has_sql_view: bool,
    pub multi_relation: bool,
    pub has_top_level_order_by: bool,
}

fn label_matches_key(dialect: NativeDialect, label: &str, key: &str) -> bool {
    match dialect {
        NativeDialect::Sqlite => label.to_lowercase() == key,
        NativeDialect::Postgres => label == key || label.to_lowercase() == key,
    }
}

fn insert_edge_weight(
    map: &mut HashMap<String, usize>,
    dialect: NativeDialect,
    label: &str,
    weight: usize,
) {
    let lower = label.to_lowercase();
    map.insert(lower, weight);
    if dialect == NativeDialect::Postgres {
        map.insert(label.to_string(), weight);
    }
}

/// Classifies a resolved Library [`GraphPlan`] and `subject_sql` under
/// `dialect`.
pub(crate) fn classify_library_plan(
    plan: &GraphPlan,
    subject_sql: &str,
    dialect: NativeDialect,
) -> LibraryPlanShape {
    let mut node_weights: HashMap<String, usize> = HashMap::with_capacity(plan.nodes.len());
    let mut all_monotone = true;
    let mut any_volatile = false;
    let mut has_sql_view = false;
    let mut uses_resolve = false;

    for node in &plan.nodes {
        match node {
            PlanNode::Leaf {
                internal_name,
                view,
            } => {
                node_weights.insert(internal_name.clone(), 1);
                if view_uses_resolve(view) {
                    uses_resolve = true;
                }
            }
            PlanNode::Terminology { internal_name, .. } => {
                node_weights.insert(internal_name.clone(), 1);
            }
            PlanNode::SqlView {
                internal_name,
                sql,
                edges,
                ..
            } => {
                has_sql_view = true;
                let mut edge_weights = HashMap::new();
                for edge in edges {
                    let w = node_weights
                        .get(&edge.target_internal_name)
                        .copied()
                        .unwrap_or(1);
                    insert_edge_weight(&mut edge_weights, dialect, &edge.label, w);
                }
                let shape = classify_query_shape_with_weights(sql, dialect, &edge_weights);
                all_monotone &= shape.monotone;
                any_volatile |= shape.volatile;
                node_weights.insert(internal_name.clone(), shape.relation_uses);
            }
        }
    }

    let mut subject_weights = HashMap::new();
    for edge in &plan.subject_edges {
        let w = node_weights
            .get(&edge.target_internal_name)
            .copied()
            .unwrap_or(1);
        insert_edge_weight(&mut subject_weights, dialect, &edge.label, w);
    }
    let subject = classify_query_shape_with_weights(subject_sql, dialect, &subject_weights);
    all_monotone &= subject.monotone;
    any_volatile |= subject.volatile;

    let row_wise = !has_sql_view
        && plan.nodes.len() == 1
        && subject.row_wise
        && match (&plan.nodes[0], subject.row_wise_label.as_deref()) {
            (PlanNode::Leaf { internal_name, .. }, Some(label_key)) => {
                plan.subject_edges.iter().any(|e| {
                    e.target_internal_name == *internal_name
                        && label_matches_key(dialect, &e.label, label_key)
                })
            }
            _ => false,
        };

    LibraryPlanShape {
        row_wise,
        monotone: all_monotone,
        volatile: any_volatile,
        uses_resolve,
        has_sql_view,
        multi_relation: subject.relation_uses >= 2,
        has_top_level_order_by: subject.has_top_level_order_by,
    }
}

/// Configuration for [`run_library_prefix_peek`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct LibraryPeekConfig {
    /// Validated caller `_limit` (`1..=1000`, default `100`).
    pub limit: usize,
    /// Server `HFS_SOF_SQLQUERY_MAX_ROWS` ceiling.
    pub config_max_rows: usize,
    /// Server `HFS_SOF_SQLQUERY_MAX_SOURCE_ROWS_PER_VD` ceiling (embedded path).
    pub max_source_rows_per_vd: usize,
    /// Request entry timestamp anchoring the wall-clock deadline.
    pub entry: Instant,
    /// Effective wait budget in seconds.
    pub effective_wait_secs: u64,
    /// Maximum live resources read per relation (`S`).
    pub max_resources: usize,
    /// Initial page / rung size (defaults to `256`).
    pub first_page_size: usize,
}

/// Output of [`run_library_peek`].
pub(crate) struct LibraryPeekOutcome {
    /// Final query result (truncated to `min(_limit, config_max_rows)`).
    pub result: QueryResult,
    /// Leaf ViewDefinition schemas in plan order (for FHIR type refinement).
    pub schemas_in_order: Vec<TableSchema>,
    /// Computed receipt for `X-HFS-Peek` and `Preference-Applied`.
    pub receipt: PeekReceipt,
}

/// Returns `true` when `Prefer: peek=cohort` is unavailable for a
/// plan-independent reason (C5), so `Prefer: handling=strict` returns `422`
/// even if subject lookup (`run.rs`) or graph resolution (`sqlquery.rs`) timed
/// out before a full plan existed.
pub(crate) fn cohort_unavailable_plan_independent(
    runner: Option<&Arc<dyn SofRunner>>,
    caller_has_cohort_filter: bool,
    patient_grant_ok: bool,
    is_view_definition_subject: bool,
) -> bool {
    let Some(runner) = runner else {
        return true;
    };
    is_view_definition_subject
        || !runner.supports_cohort()
        || (caller_has_cohort_filter && !runner.supports_caller_cohort())
        || (!caller_has_cohort_filter && !patient_grant_ok)
}

struct LeafDescriptor {
    internal_name: String,
    resource_type: String,
    /// Per-page ceiling reported by `runner.max_slice_page(view)`.
    max_slice_page: Option<usize>,
}

/// Returns `true` when `resource_type` is `Patient` or belongs to the FHIR
/// `Patient` compartment for `fhir_version`.
pub(crate) fn is_patient_compartment_type(fhir_version: FhirVersion, resource_type: &str) -> bool {
    !resource_type.is_empty()
        && (resource_type == "Patient"
            || !helios_fhir::compartment_params(fhir_version, "Patient", resource_type).is_empty())
}

/// Returns `true` when at least one `PlanNode::Leaf` in `plan` reads `Patient`
/// or a `Patient`-compartment resource type.
pub(crate) fn plan_has_patient_compartment_leaf(
    plan: &GraphPlan,
    fhir_version: FhirVersion,
) -> bool {
    plan.nodes.iter().any(|node| match node {
        PlanNode::Leaf { view, .. } => view
            .get("resource")
            .and_then(Value::as_str)
            .is_some_and(|rt| is_patient_compartment_type(fhir_version, rt)),
        _ => false,
    })
}

/// Cohort execution parameters when a Library peek selects cohort mode.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LibraryCohortConfig {
    /// FHIR version used to look up Patient compartment search parameters.
    pub fhir_version: FhirVersion,
    /// Requested `patients=K` value for server-picked cohorts (default `50`).
    pub patients_k: usize,
    /// Maximum patient cohort size (`HFS_SOF_PEEK_MAX_PATIENTS`) applied when
    /// capping caller-supplied Groups/patient lists.
    pub max_patients: usize,
}

fn map_bound_error(e: SofError) -> SqlQueryError {
    match e {
        SofError::Unavailable(msg) => SqlQueryError::SourceUnavailable(msg),
        other => SqlQueryError::SourceStream(format!("peek page bound failed: {other}")),
    }
}

fn hit_row_cap(returned_len: usize, limit: usize, config_max_rows: usize) -> bool {
    returned_len > limit || (config_max_rows <= limit && returned_len >= config_max_rows)
}

/// Prepared cohort slices and metadata for a single OneShot cohort execution.
struct PreparedCohort {
    slices: HashMap<String, ViewSlice>,
    patients: usize,
    caller_picked: bool,
    cohort_truncated: bool,
    any_leaf_capped: bool,
    has_prefix_non_compartment: bool,
    resources: usize,
}

enum CohortPrep {
    Ready(PreparedCohort),
    /// One of the cohort ID / Group / bound lookups timed out; caller falls
    /// back to OneShot prefix with whatever budget remains.
    TimedOut,
}

/// Resolves cohort patient references and per-leaf slices (`ViewSlice::Ids` for
/// Patient / Patient-compartment leaves; prefix `Range` or `Ids([])` for
/// non-compartment leaves) under `deadline`.
#[allow(clippy::too_many_arguments)]
async fn prepare_cohort_slices(
    runner: &Arc<dyn SofRunner>,
    tenant: &TenantContext,
    base_filters: &ViewFilters,
    leaves: &[LeafDescriptor],
    config: LibraryPeekConfig,
    cohort: LibraryCohortConfig,
    deadline: Instant,
) -> Result<CohortPrep, SqlQueryError> {
    let caller_picked = !base_filters.patient.is_empty() || !base_filters.group.is_empty();

    // 1. Determine the patient cohort references (sorted bytewise, deduped).
    // Caller-picked references keep their original `Patient/` structure and are
    // normalized once via the same rule `runtime.rs` uses (`Patient/` added
    // only when absent) so `Patient/Patient/p` is never stripped twice.
    let (cohort_refs, cohort_truncated, first_k_budget_capped) = if caller_picked {
        let group_docs = if !base_filters.group.is_empty() {
            let Some(rem) = remaining_until(deadline) else {
                return Ok(CohortPrep::TimedOut);
            };
            let budgeted = runner.with_statement_timeout(rem);
            let active = budgeted.as_deref().unwrap_or(runner.as_ref());
            match tokio::time::timeout(
                rem,
                active.load_live_groups(tenant, base_filters.fhir_version, &base_filters.group),
            )
            .await
            {
                Ok(Ok(docs)) => docs,
                Ok(Err(SofError::Timeout(_))) | Err(_) => {
                    return Ok(CohortPrep::TimedOut);
                }
                Ok(Err(e)) => return Err(map_bound_error(e)),
            }
        } else {
            Vec::new()
        };
        // Keep `runtime.rs` combination rule: union of live Group Patient
        // members and explicit `patient` references.
        let mut refs: Vec<String> = Vec::new();
        if !base_filters.group.is_empty() {
            refs.extend(helios_sof::resolve_group_members_to_patient_refs(
                &base_filters.group,
                &group_docs,
            ));
        }
        refs.extend(base_filters.patient.iter().cloned());
        for r in &mut refs {
            if !r.starts_with("Patient/") {
                *r = format!("Patient/{r}");
            }
        }
        refs.sort();
        refs.dedup();
        let truncated = refs.len() > cohort.max_patients;
        if truncated {
            refs.truncate(cohort.max_patients);
        }
        (refs, truncated, false)
    } else {
        let Some(rem) = remaining_until(deadline) else {
            return Ok(CohortPrep::TimedOut);
        };
        let budgeted = runner.with_statement_timeout(rem);
        let active = budgeted.as_deref().unwrap_or(runner.as_ref());
        let (first_k, has_more) = match tokio::time::timeout(
            rem,
            active.cohort_resource_ids(
                tenant,
                cohort.fhir_version,
                "Patient",
                CohortSource::FirstK {
                    k: cohort.patients_k,
                    stored_version: base_filters.fhir_version,
                    since: base_filters.since,
                },
                cohort.patients_k,
            ),
        )
        .await
        {
            Ok(Ok(Some((ids, has_more)))) => (ids, has_more),
            Ok(Ok(None)) => {
                return Err(SqlQueryError::Internal(
                    "cohort runner returned None for FirstK(Patient)".to_string(),
                ));
            }
            Ok(Err(SofError::Timeout(_))) | Err(_) => {
                return Ok(CohortPrep::TimedOut);
            }
            Ok(Err(e)) => return Err(map_bound_error(e)),
        };
        // If the runner reported `capped = true` before reaching `patients_k`
        // (e.g. MongoDB's 8 MiB BSON `$in` budget), mark the cohort capped so
        // `stop=scan` is emitted alongside the shrunk `patients=K'`.
        let budget_capped = has_more && first_k.len() < cohort.patients_k;
        (first_k, false, budget_capped)
    };

    let patients = cohort_refs.len();
    let mut slices: HashMap<String, ViewSlice> = HashMap::with_capacity(leaves.len());
    let mut resources = 0usize;
    let mut any_leaf_capped = first_k_budget_capped;
    let mut has_prefix_non_compartment = false;

    // Cache per `(resource_type, leaf_cap)` within this request to avoid
    // repeating identical compartment/bound lookups across multiple leaves of
    // the same type.
    type CohortIdLookup = Option<(Arc<[String]>, bool)>;
    let mut id_cache: HashMap<(String, usize), CohortIdLookup> = HashMap::new();
    let mut prefix_cache: HashMap<(String, usize), PageBound> = HashMap::new();

    for leaf in leaves {
        let leaf_cap = match leaf.max_slice_page {
            Some(cap) => config.max_resources.min(cap),
            None => config.max_resources,
        };
        if leaf.resource_type == "Patient" {
            if cohort_refs.is_empty() {
                slices.insert(leaf.internal_name.clone(), ViewSlice::Ids(Arc::from([])));
                continue;
            }
            if !caller_picked {
                // Server-picked `FirstK` IDs are already live Patient IDs in
                // bytewise order; enforce `leaf_cap` without a second query.
                let capped = cohort_refs.len() > leaf_cap;
                let kept = if capped {
                    &cohort_refs[..leaf_cap]
                } else {
                    &cohort_refs[..]
                };
                any_leaf_capped |= capped;
                resources = resources.saturating_add(kept.len());
                slices.insert(leaf.internal_name.clone(), ViewSlice::Ids(Arc::from(kept)));
            } else {
                let key = (leaf.resource_type.clone(), leaf_cap);
                let (ids, capped) = if let Some(Some(cached)) = id_cache.get(&key) {
                    cached.clone()
                } else {
                    let Some(rem) = remaining_until(deadline) else {
                        return Ok(CohortPrep::TimedOut);
                    };
                    let budgeted = runner.with_statement_timeout(rem);
                    let active = budgeted.as_deref().unwrap_or(runner.as_ref());
                    let fetched = match tokio::time::timeout(
                        rem,
                        active.cohort_resource_ids(
                            tenant,
                            cohort.fhir_version,
                            "Patient",
                            CohortSource::Patients(&cohort_refs),
                            leaf_cap,
                        ),
                    )
                    .await
                    {
                        Ok(Ok(Some((ids, capped)))) => (Arc::<[String]>::from(ids), capped),
                        Ok(Ok(None)) => {
                            return Err(SqlQueryError::Internal(
                                "cohort runner returned None for Patient leaf".to_string(),
                            ));
                        }
                        Ok(Err(SofError::Timeout(_))) | Err(_) => {
                            return Ok(CohortPrep::TimedOut);
                        }
                        Ok(Err(e)) => return Err(map_bound_error(e)),
                    };
                    id_cache.insert(key, Some(fetched.clone()));
                    fetched
                };
                any_leaf_capped |= capped;
                resources = resources.saturating_add(ids.len());
                slices.insert(leaf.internal_name.clone(), ViewSlice::Ids(ids));
            }
            continue;
        }

        // Non-Patient leaf: check compartment membership.
        let is_compartment = is_patient_compartment_type(cohort.fhir_version, &leaf.resource_type);
        if is_compartment {
            if cohort_refs.is_empty() {
                slices.insert(leaf.internal_name.clone(), ViewSlice::Ids(Arc::from([])));
                continue;
            }
            let key = (leaf.resource_type.clone(), leaf_cap);
            let resolved = if let Some(cached) = id_cache.get(&key) {
                cached.clone()
            } else {
                let Some(rem) = remaining_until(deadline) else {
                    return Ok(CohortPrep::TimedOut);
                };
                let budgeted = runner.with_statement_timeout(rem);
                let active = budgeted.as_deref().unwrap_or(runner.as_ref());
                let fetched = match tokio::time::timeout(
                    rem,
                    active.cohort_resource_ids(
                        tenant,
                        cohort.fhir_version,
                        &leaf.resource_type,
                        CohortSource::Patients(&cohort_refs),
                        leaf_cap,
                    ),
                )
                .await
                {
                    Ok(Ok(opt)) => opt.map(|(ids, capped)| (Arc::<[String]>::from(ids), capped)),
                    Ok(Err(SofError::Timeout(_))) | Err(_) => {
                        return Ok(CohortPrep::TimedOut);
                    }
                    Ok(Err(e)) => return Err(map_bound_error(e)),
                };
                id_cache.insert(key, fetched.clone());
                fetched
            };
            let Some((ids, capped)) = resolved else {
                return Err(SqlQueryError::Internal(format!(
                    "cohort runner returned None for Patient-compartment leaf '{}'",
                    leaf.resource_type
                )));
            };
            any_leaf_capped |= capped;
            resources = resources.saturating_add(ids.len());
            slices.insert(leaf.internal_name.clone(), ViewSlice::Ids(ids));
            continue;
        }

        // Non-compartment leaf:
        // - Under caller-picked cohort: `Ids([])` (matches caller patient/group semantics).
        // - Under server-picked cohort: prefix `Range("", through_cap)`.
        if caller_picked {
            slices.insert(leaf.internal_name.clone(), ViewSlice::Ids(Arc::from([])));
        } else {
            has_prefix_non_compartment = true;
            let key = (leaf.resource_type.clone(), leaf_cap);
            let bound = if let Some(cached) = prefix_cache.get(&key) {
                cached.clone()
            } else {
                let Some(rem) = remaining_until(deadline) else {
                    return Ok(CohortPrep::TimedOut);
                };
                let budgeted = runner.with_statement_timeout(rem);
                let active = budgeted.as_deref().unwrap_or(runner.as_ref());
                let fetched = match tokio::time::timeout(
                    rem,
                    active.peek_page_bound(tenant, &leaf.resource_type, "", leaf_cap),
                )
                .await
                {
                    Ok(Ok(b)) => b,
                    Ok(Err(SofError::Timeout(_))) | Err(_) => {
                        return Ok(CohortPrep::TimedOut);
                    }
                    Ok(Err(e)) => return Err(map_bound_error(e)),
                };
                prefix_cache.insert(key, fetched.clone());
                fetched
            };
            if bound.has_more {
                any_leaf_capped = true;
            }
            resources = resources.saturating_add(bound.count);
            let slice = match bound.through {
                Some(through) => ViewSlice::Range {
                    after: String::new(),
                    through,
                },
                None => ViewSlice::Range {
                    after: String::new(),
                    through: String::new(),
                },
            };
            slices.insert(leaf.internal_name.clone(), slice);
        }
    }

    Ok(CohortPrep::Ready(PreparedCohort {
        slices,
        patients,
        caller_picked,
        cohort_truncated,
        any_leaf_capped,
        has_prefix_non_compartment,
        resources,
    }))
}

/// Executes a SQL Query / SQL View Library under `Prefer: peek` (prefix mode).
///
/// Thin test wrapper around [`run_library_peek`] with `cohort = None`.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_library_prefix_peek(
    runner: &Arc<dyn SofRunner>,
    tenant: &TenantContext,
    base_filters: &ViewFilters,
    plan: &GraphPlan,
    subject_sql: &str,
    subject_bindings: &[BoundParam],
    config: LibraryPeekConfig,
    materialized: &AtomicUsize,
) -> Result<LibraryPeekOutcome, SqlQueryError> {
    let dialect = runner.native_sql_dialect().unwrap_or(NativeDialect::Sqlite);
    let shape = classify_library_plan(plan, subject_sql, dialect);
    run_library_peek(
        runner,
        tenant,
        base_filters,
        plan,
        shape,
        subject_sql,
        subject_bindings,
        config,
        None,
        materialized,
    )
    .await
}

/// Executes a SQL Query / SQL View Library under `Prefer: peek` in either
/// prefix mode (`cohort == None`) or cohort mode (`cohort == Some(...)`).
///
/// Always performs an empty-slice validation run first (`Range("", "")` on
/// every leaf, `max_rows = 1`, budget `max(remaining, 250 ms)`) to surface
/// SQL/compile errors as 4xx and obtain output columns. Then runs:
/// - **Cohort OneShot** when `cohort` is `Some(...)`: resolves patient cohort
///   IDs and per-leaf slices, falling back to OneShot prefix on any lookup
///   timeout, then executes the plan once; or
/// - **RowWise loop** when `cohort` is `None` and the plan is a single plain
///   SELECT over one leaf ViewDefinition; or
/// - **OneShot growth ladder** (`first_page_size`, ×4 up to
///   `min(S, max_slice_page)`) otherwise, keeping the last completed rung if a
///   later rung times out.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_library_peek(
    runner: &Arc<dyn SofRunner>,
    tenant: &TenantContext,
    base_filters: &ViewFilters,
    plan: &GraphPlan,
    shape: LibraryPlanShape,
    subject_sql: &str,
    subject_bindings: &[BoundParam],
    config: LibraryPeekConfig,
    cohort: Option<LibraryCohortConfig>,
    materialized: &AtomicUsize,
) -> Result<LibraryPeekOutcome, SqlQueryError> {
    let budget = Duration::from_secs(config.effective_wait_secs).saturating_sub(FORMAT_RESERVE);
    let deadline = config.entry + budget;

    let leaves: Vec<LeafDescriptor> = plan
        .nodes
        .iter()
        .filter_map(|node| match node {
            PlanNode::Leaf {
                internal_name,
                view,
            } => Some(LeafDescriptor {
                internal_name: internal_name.clone(),
                resource_type: view
                    .get("resource")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                max_slice_page: runner.max_slice_page(view).map(|n| n.max(1)),
            }),
            _ => None,
        })
        .collect();

    let embedded_sql_view = shape.has_sql_view && runner.native_sql_dialect().is_none();

    let finish = |result: QueryResult,
                  schemas_in_order: Vec<TableSchema>,
                  stop: StopReason,
                  all_leaves_whole: bool,
                  resources: usize| {
        let elapsed_ms = u64::try_from(config.entry.elapsed().as_millis()).unwrap_or(u64::MAX);
        let receipt = PeekReceipt::compute_library(LibraryReceiptInput {
            all_leaves_whole,
            stop,
            monotone: shape.monotone,
            volatile: shape.volatile,
            uses_resolve: shape.uses_resolve,
            embedded_sql_view,
            multi_relation: shape.multi_relation,
            applied_mode: AppliedPeekMode::Prefix,
            rows: result.rows.len(),
            resources,
            elapsed_ms,
            effective_wait_secs: config.effective_wait_secs,
        });
        LibraryPeekOutcome {
            result,
            schemas_in_order,
            receipt,
        }
    };

    // Step 1: Upfront validation run (`Range("", "")` on every leaf, max_rows=1,
    // budget = max(remaining, 250 ms)) to surface SQL/compile errors and obtain
    // the column list.
    let empty_slices: HashMap<String, ViewSlice> = leaves
        .iter()
        .map(|leaf| {
            (
                leaf.internal_name.clone(),
                ViewSlice::Range {
                    after: String::new(),
                    through: String::new(),
                },
            )
        })
        .collect();

    let (val_columns, val_column_types, leaf_schemas) = {
        let val_budget = remaining_until(deadline)
            .unwrap_or(Duration::ZERO)
            .max(VALIDATION_MIN_BUDGET);
        let val_deadline = Instant::now() + val_budget;
        let val_limits = ExecLimits {
            max_source_rows_per_vd: config.max_source_rows_per_vd,
            max_rows: 1,
            timeout_secs: config.effective_wait_secs,
            bound_materialization: true,
            deadline: Some(val_deadline),
            peek: true,
            peek_order: PeekOrder::Preserve,
        };
        match tokio::time::timeout(
            val_budget,
            execute_plan_counting(
                runner,
                tenant,
                base_filters,
                plan,
                subject_sql,
                subject_bindings,
                val_limits,
                LeafSlices::Bounded(&empty_slices),
                materialized,
            ),
        )
        .await
        {
            Ok(Ok((val_res, val_schemas))) => (val_res.columns, val_res.column_types, val_schemas),
            Ok(Err(SqlQueryError::Timeout { .. })) | Err(_) => {
                let empty = QueryResult {
                    columns: Vec::new(),
                    column_types: Vec::new(),
                    rows: Vec::new(),
                };
                return Ok(finish(empty, Vec::new(), StopReason::Time, false, 0));
            }
            Ok(Err(SqlQueryError::DependencyRowCapExceeded { .. })) => {
                let empty = QueryResult {
                    columns: Vec::new(),
                    column_types: Vec::new(),
                    rows: Vec::new(),
                };
                return Ok(finish(empty, Vec::new(), StopReason::Scan, false, 0));
            }
            Ok(Err(e)) => return Err(e),
        }
    };

    let peek_order = if shape.has_top_level_order_by || val_columns.is_empty() {
        PeekOrder::Preserve
    } else {
        PeekOrder::Canonical {
            columns: val_columns.len(),
        }
    };

    // If setup or validation already consumed the budget, return 200 stop=time
    // with the validation run's columns.
    if remaining_until(deadline).is_none() {
        let empty = QueryResult {
            columns: val_columns,
            column_types: val_column_types,
            rows: Vec::new(),
        };
        return Ok(finish(empty, leaf_schemas, StopReason::Time, false, 0));
    }

    let fetch_limit = config.limit.saturating_add(1).min(config.config_max_rows);
    let final_cap = config.limit.min(config.config_max_rows);

    // Step 2a: Cohort OneShot path (when selected). Falls through to the
    // OneShot prefix ladder if any cohort ID / Group / bound lookup times out.
    if let Some(cohort_cfg) = cohort {
        for leaf in &leaves {
            if leaf.resource_type.is_empty() {
                return Err(SqlQueryError::Internal(format!(
                    "leaf dependency '{}' is missing resource type",
                    leaf.internal_name
                )));
            }
        }
        if !leaves.is_empty() && config.max_resources == 0 {
            let empty = QueryResult {
                columns: val_columns,
                column_types: val_column_types,
                rows: Vec::new(),
            };
            return Ok(finish(empty, leaf_schemas, StopReason::Scan, false, 0));
        }

        match prepare_cohort_slices(
            runner,
            tenant,
            base_filters,
            &leaves,
            config,
            cohort_cfg,
            deadline,
        )
        .await?
        {
            CohortPrep::TimedOut => {
                // Fall back to OneShot prefix ladder with whatever budget
                // remains (or `stop=time, rows=0` if expired).
            }
            CohortPrep::Ready(prep) => {
                let finish_cohort = |result: QueryResult,
                                     schemas_in_order: Vec<TableSchema>,
                                     stop: StopReason,
                                     any_leaf_capped: bool,
                                     resources: usize| {
                    let elapsed_ms =
                        u64::try_from(config.entry.elapsed().as_millis()).unwrap_or(u64::MAX);
                    let receipt = PeekReceipt::compute_cohort(CohortReceiptInput {
                        patients: prep.patients,
                        caller_picked: prep.caller_picked,
                        cohort_truncated: prep.cohort_truncated,
                        any_leaf_capped,
                        has_prefix_non_compartment: prep.has_prefix_non_compartment,
                        stop,
                        monotone: shape.monotone,
                        volatile: shape.volatile,
                        uses_resolve: shape.uses_resolve,
                        embedded_sql_view,
                        multi_relation: shape.multi_relation,
                        rows: result.rows.len(),
                        resources,
                        elapsed_ms,
                        effective_wait_secs: config.effective_wait_secs,
                    });
                    LibraryPeekOutcome {
                        result,
                        schemas_in_order,
                        receipt,
                    }
                };

                let Some(rem) = remaining_until(deadline) else {
                    let empty = QueryResult {
                        columns: val_columns,
                        column_types: val_column_types,
                        rows: Vec::new(),
                    };
                    return Ok(finish_cohort(
                        empty,
                        leaf_schemas,
                        StopReason::Time,
                        prep.any_leaf_capped,
                        0,
                    ));
                };

                let cohort_limits = ExecLimits {
                    max_source_rows_per_vd: config.max_source_rows_per_vd,
                    max_rows: fetch_limit,
                    timeout_secs: config.effective_wait_secs,
                    bound_materialization: true,
                    deadline: Some(deadline),
                    peek: true,
                    peek_order,
                };

                // B14 / B4: When a caller cohort was neither truncated nor
                // capped on any leaf, execute the ordinary filtered statement
                // (caller `patient`/`group` filters alone, no `ViewSlice::Ids`)
                // under the peek deadline, `max_rows`, and canonical wrapper so
                // the result is the full run itself (`complete=?1, fidelity=exact`).
                // Otherwise execute the sliced form while keeping `base_filters`
                // intact so rows whose membership changed between probe and
                // execution can never appear.
                let leaf_slices =
                    if prep.caller_picked && !prep.cohort_truncated && !prep.any_leaf_capped {
                        LeafSlices::Unbounded
                    } else {
                        LeafSlices::Bounded(&prep.slices)
                    };

                return match tokio::time::timeout(
                    rem,
                    execute_plan_counting(
                        runner,
                        tenant,
                        base_filters,
                        plan,
                        subject_sql,
                        subject_bindings,
                        cohort_limits,
                        leaf_slices,
                        materialized,
                    ),
                )
                .await
                {
                    Ok(Ok((mut res, _))) => {
                        if res.columns.len() == val_columns.len() {
                            res.columns = val_columns;
                        }
                        let hit = hit_row_cap(res.rows.len(), config.limit, config.config_max_rows);
                        if res.rows.len() > final_cap {
                            res.rows.truncate(final_cap);
                        }
                        let stop = if hit {
                            StopReason::Rows
                        } else if prep.any_leaf_capped || prep.cohort_truncated {
                            StopReason::Scan
                        } else {
                            StopReason::End
                        };
                        Ok(finish_cohort(
                            res,
                            leaf_schemas,
                            stop,
                            prep.any_leaf_capped,
                            prep.resources,
                        ))
                    }
                    Ok(Err(SqlQueryError::Timeout { .. })) | Err(_) => {
                        let empty = QueryResult {
                            columns: val_columns,
                            column_types: val_column_types,
                            rows: Vec::new(),
                        };
                        Ok(finish_cohort(
                            empty,
                            leaf_schemas,
                            StopReason::Time,
                            prep.any_leaf_capped,
                            0,
                        ))
                    }
                    Ok(Err(SqlQueryError::DependencyRowCapExceeded { .. })) => {
                        let empty = QueryResult {
                            columns: val_columns,
                            column_types: val_column_types,
                            rows: Vec::new(),
                        };
                        Ok(finish_cohort(
                            empty,
                            leaf_schemas,
                            StopReason::Scan,
                            true,
                            0,
                        ))
                    }
                    Ok(Err(e)) => Err(e),
                };
            }
        }
    }

    // Step 2b: Dispatch to RowWise loop (prefix mode only) or OneShot growth ladder.
    if cohort.is_none() && shape.row_wise && leaves.len() == 1 {
        let leaf = &leaves[0];
        if leaf.resource_type.is_empty() {
            return Err(SqlQueryError::Internal(format!(
                "leaf dependency '{}' is missing resource type",
                leaf.internal_name
            )));
        }

        let mut cursor = String::new();
        let mut page_size = config.first_page_size.max(1);
        if let Some(cap) = leaf.max_slice_page {
            page_size = page_size.min(cap);
        }
        let mut resources_read = 0usize;
        let mut rows: Vec<Vec<Option<Value>>> = Vec::new();
        let mut column_types = val_column_types;

        let make_result = |columns: Vec<String>,
                           column_types: Vec<ColumnFhirType>,
                           rows: Vec<Vec<Option<Value>>>| QueryResult {
            columns,
            column_types,
            rows,
        };

        loop {
            let Some(remaining) = remaining_until(deadline) else {
                return Ok(finish(
                    make_result(val_columns, column_types, rows),
                    leaf_schemas,
                    StopReason::Time,
                    false,
                    resources_read,
                ));
            };

            let mut want = page_size.min(config.max_resources.saturating_sub(resources_read));
            if let Some(cap) = leaf.max_slice_page {
                want = want.min(cap);
            }
            if want == 0 {
                return Ok(finish(
                    make_result(val_columns, column_types, rows),
                    leaf_schemas,
                    StopReason::Scan,
                    false,
                    resources_read,
                ));
            }

            let budgeted = runner.with_statement_timeout(remaining);
            let active = budgeted.as_deref().unwrap_or(runner.as_ref());
            let bound = match tokio::time::timeout(
                remaining,
                active.peek_page_bound(tenant, &leaf.resource_type, &cursor, want),
            )
            .await
            {
                Ok(Ok(b)) => b,
                Ok(Err(SofError::Timeout(_))) | Err(_) => {
                    return Ok(finish(
                        make_result(val_columns, column_types, rows),
                        leaf_schemas,
                        StopReason::Time,
                        false,
                        resources_read,
                    ));
                }
                Ok(Err(e)) => return Err(map_bound_error(e)),
            };

            let Some(through) = bound.through else {
                let (stop, whole) = if bound.has_more {
                    (StopReason::Scan, false)
                } else {
                    (StopReason::End, true)
                };
                return Ok(finish(
                    make_result(val_columns, column_types, rows),
                    leaf_schemas,
                    stop,
                    whole,
                    resources_read,
                ));
            };

            let Some(rem) = remaining_until(deadline) else {
                return Ok(finish(
                    make_result(val_columns, column_types, rows),
                    leaf_schemas,
                    StopReason::Time,
                    false,
                    resources_read,
                ));
            };

            let need = fetch_limit.saturating_sub(rows.len());
            if need == 0 {
                return Ok(finish(
                    make_result(val_columns, column_types, rows),
                    leaf_schemas,
                    StopReason::Rows,
                    false,
                    resources_read,
                ));
            }

            let mut page_slices = HashMap::with_capacity(1);
            page_slices.insert(
                leaf.internal_name.clone(),
                ViewSlice::Range {
                    after: cursor.clone(),
                    through: through.clone(),
                },
            );
            let page_limits = ExecLimits {
                max_source_rows_per_vd: config.max_source_rows_per_vd,
                max_rows: need,
                timeout_secs: config.effective_wait_secs,
                bound_materialization: true,
                deadline: Some(deadline),
                peek: true,
                peek_order,
            };

            let page_res = match tokio::time::timeout(
                rem,
                execute_plan_counting(
                    runner,
                    tenant,
                    base_filters,
                    plan,
                    subject_sql,
                    subject_bindings,
                    page_limits,
                    LeafSlices::Bounded(&page_slices),
                    materialized,
                ),
            )
            .await
            {
                Ok(Ok((res, _))) => res,
                Ok(Err(SqlQueryError::Timeout { .. })) | Err(_) => {
                    return Ok(finish(
                        make_result(val_columns, column_types, rows),
                        leaf_schemas,
                        StopReason::Time,
                        false,
                        resources_read,
                    ));
                }
                Ok(Err(SqlQueryError::DependencyRowCapExceeded { .. })) => {
                    return Ok(finish(
                        make_result(val_columns, column_types, rows),
                        leaf_schemas,
                        StopReason::Scan,
                        false,
                        resources_read,
                    ));
                }
                Ok(Err(e)) => return Err(e),
            };

            // Each column takes the first non-null/non-default type seen across pages.
            for (dst, src) in column_types.iter_mut().zip(&page_res.column_types) {
                if matches!(dst, ColumnFhirType::String(_))
                    && !matches!(src, ColumnFhirType::String(_))
                {
                    *dst = src.clone();
                }
            }
            rows.extend(page_res.rows);
            resources_read = resources_read.saturating_add(bound.count);

            if hit_row_cap(rows.len(), config.limit, config.config_max_rows) {
                if rows.len() > final_cap {
                    rows.truncate(final_cap);
                }
                return Ok(finish(
                    make_result(val_columns, column_types, rows),
                    leaf_schemas,
                    StopReason::Rows,
                    !bound.has_more,
                    resources_read,
                ));
            }

            if !bound.has_more {
                return Ok(finish(
                    make_result(val_columns, column_types, rows),
                    leaf_schemas,
                    StopReason::End,
                    true,
                    resources_read,
                ));
            }

            if resources_read >= config.max_resources {
                return Ok(finish(
                    make_result(val_columns, column_types, rows),
                    leaf_schemas,
                    StopReason::Scan,
                    false,
                    resources_read,
                ));
            }

            cursor = through;
            page_size = page_size.saturating_mul(PAGE_GROWTH_FACTOR);
        }
    }

    // OneShot growth ladder (also handles zero-leaf plans in a single rung):
    // start at `first_page_size`, multiply by 4 up to `min(S, max_slice_page)`
    // per leaf, keeping the last completed rung on timeout.
    for leaf in &leaves {
        if leaf.resource_type.is_empty() {
            return Err(SqlQueryError::Internal(format!(
                "leaf dependency '{}' is missing resource type",
                leaf.internal_name
            )));
        }
    }
    if !leaves.is_empty() && config.max_resources == 0 {
        let empty = QueryResult {
            columns: val_columns,
            column_types: val_column_types,
            rows: Vec::new(),
        };
        return Ok(finish(empty, leaf_schemas, StopReason::Scan, false, 0));
    }

    struct CompletedRung {
        result: QueryResult,
        resources: usize,
    }

    // Per-request cache of already-exhausted resource types (`!has_more`).
    let mut exhausted_bounds: HashMap<String, PageBound> = HashMap::new();

    let mut rung_s = config.first_page_size.max(1);
    let mut last_completed: Option<CompletedRung> = None;

    let timed_out = loop {
        if remaining_until(deadline).is_none() {
            break true;
        }

        let mut slices: HashMap<String, ViewSlice> = HashMap::with_capacity(leaves.len());
        let mut rung_resources = 0usize;
        let mut all_whole = true;
        let mut any_can_grow = false;
        let mut bound_timed_out = false;

        for leaf in &leaves {
            let leaf_cap = match leaf.max_slice_page {
                Some(cap) => config.max_resources.min(cap),
                None => config.max_resources,
            };
            let want = rung_s.min(leaf_cap);

            let bound = if let Some(ex) = exhausted_bounds
                .get(&leaf.resource_type)
                .filter(|b| b.count <= want)
            {
                ex.clone()
            } else {
                let Some(rem) = remaining_until(deadline) else {
                    bound_timed_out = true;
                    break;
                };
                let budgeted = runner.with_statement_timeout(rem);
                let active = budgeted.as_deref().unwrap_or(runner.as_ref());
                let fetched = match tokio::time::timeout(
                    rem,
                    active.peek_page_bound(tenant, &leaf.resource_type, "", want),
                )
                .await
                {
                    Ok(Ok(b)) => b,
                    Ok(Err(SofError::Timeout(_))) | Err(_) => {
                        bound_timed_out = true;
                        break;
                    }
                    Ok(Err(e)) => return Err(map_bound_error(e)),
                };
                if !fetched.has_more {
                    exhausted_bounds.insert(leaf.resource_type.clone(), fetched.clone());
                }
                fetched
            };

            rung_resources = rung_resources.saturating_add(bound.count);
            if bound.has_more {
                all_whole = false;
                if want < leaf_cap {
                    any_can_grow = true;
                }
            }
            let slice = match bound.through {
                Some(through) => ViewSlice::Range {
                    after: String::new(),
                    through,
                },
                None => ViewSlice::Range {
                    after: String::new(),
                    through: String::new(),
                },
            };
            slices.insert(leaf.internal_name.clone(), slice);
        }

        if bound_timed_out {
            break true;
        }

        let Some(rem) = remaining_until(deadline) else {
            break true;
        };

        let rung_limits = ExecLimits {
            max_source_rows_per_vd: config.max_source_rows_per_vd,
            max_rows: fetch_limit,
            timeout_secs: config.effective_wait_secs,
            bound_materialization: true,
            deadline: Some(deadline),
            peek: true,
            peek_order,
        };

        match tokio::time::timeout(
            rem,
            execute_plan_counting(
                runner,
                tenant,
                base_filters,
                plan,
                subject_sql,
                subject_bindings,
                rung_limits,
                LeafSlices::Bounded(&slices),
                materialized,
            ),
        )
        .await
        {
            Ok(Ok((mut res, _))) => {
                if res.columns.len() == val_columns.len() {
                    res.columns = val_columns.clone();
                }
                let hit = hit_row_cap(res.rows.len(), config.limit, config.config_max_rows);
                if res.rows.len() > final_cap {
                    res.rows.truncate(final_cap);
                }
                if hit {
                    return Ok(finish(
                        res,
                        leaf_schemas,
                        StopReason::Rows,
                        all_whole,
                        rung_resources,
                    ));
                }
                if all_whole {
                    return Ok(finish(
                        res,
                        leaf_schemas,
                        StopReason::End,
                        true,
                        rung_resources,
                    ));
                }
                if !any_can_grow {
                    return Ok(finish(
                        res,
                        leaf_schemas,
                        StopReason::Scan,
                        false,
                        rung_resources,
                    ));
                }
                last_completed = Some(CompletedRung {
                    result: res,
                    resources: rung_resources,
                });
                rung_s = rung_s.saturating_mul(PAGE_GROWTH_FACTOR);
            }
            Ok(Err(SqlQueryError::Timeout { .. })) | Err(_) => {
                break true;
            }
            Ok(Err(SqlQueryError::DependencyRowCapExceeded { .. })) => {
                let (result, resources) = match last_completed {
                    Some(prev) => (prev.result, prev.resources),
                    None => (
                        QueryResult {
                            columns: val_columns,
                            column_types: val_column_types,
                            rows: Vec::new(),
                        },
                        0,
                    ),
                };
                return Ok(finish(
                    result,
                    leaf_schemas,
                    StopReason::Scan,
                    false,
                    resources,
                ));
            }
            Ok(Err(e)) => return Err(e),
        }
    };

    debug_assert!(timed_out);
    let (result, resources) = match last_completed {
        Some(prev) => (prev.result, prev.resources),
        None => (
            QueryResult {
                columns: val_columns,
                column_types: val_column_types,
                rows: Vec::new(),
            },
            0,
        ),
    };
    Ok(finish(
        result,
        leaf_schemas,
        StopReason::Time,
        false,
        resources,
    ))
}

// ============================================================================
// RFC 7240 `Prefer` header parser
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedPreference {
    name: String,
    value: Option<String>,
    params: Vec<(String, Option<String>)>,
}

/// Parses every `Prefer` header line in `headers` into ordered preferences,
/// preserving `;` parameters and handling RFC 7240 quoted-strings.
fn parse_prefer_headers(headers: &HeaderMap) -> Vec<ParsedPreference> {
    let mut out = Vec::new();
    for raw in headers.get_all("prefer") {
        let Ok(line) = raw.to_str() else {
            continue;
        };
        for item in split_unquoted(line, ',') {
            let trimmed = item.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(pref) = parse_single_preference(trimmed) {
                out.push(pref);
            }
        }
    }
    out
}

fn parse_single_preference(raw: &str) -> Option<ParsedPreference> {
    let mut parts = split_unquoted(raw, ';').into_iter();
    let head = parts.next()?.trim();
    if head.is_empty() {
        return None;
    }
    let (name, value) = split_name_value(head);
    if name.is_empty() {
        return None;
    }
    let mut params = Vec::new();
    for part in parts {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let (k, v) = split_name_value(p);
        if !k.is_empty() {
            params.push((k, v));
        }
    }
    Some(ParsedPreference {
        name,
        value,
        params,
    })
}

fn split_name_value(token: &str) -> (String, Option<String>) {
    let mut in_quotes = false;
    let mut escaped = false;
    let mut eq_idx = None;
    for (idx, ch) in token.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '=' if !in_quotes => {
                eq_idx = Some(idx);
                break;
            }
            _ => {}
        }
    }
    match eq_idx {
        None => (token.trim().to_string(), None),
        Some(idx) => {
            let name = token[..idx].trim().to_string();
            let raw_val = token[idx + 1..].trim();
            (name, Some(unquote(raw_val)))
        }
    }
}

fn unquote(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut escaped = false;
        for ch in inner.chars() {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else {
                out.push(ch);
            }
        }
        out
    } else {
        raw.to_string()
    }
}

fn split_unquoted(input: &str, delim: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            c if c == delim && !in_quotes => {
                parts.push(&input[start..idx]);
                start = idx + ch.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&input[start..]);
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_settings() -> PeekSettings {
        PeekSettings {
            enabled: true,
            default_wait_secs: 5,
            max_wait_secs: 30,
            max_resources: 50_000,
            max_patients: 1_000,
            first_page_size: 256,
        }
    }

    fn headers_with(lines: &[&str]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for line in lines {
            map.append("prefer", HeaderValue::from_str(line).unwrap());
        }
        map
    }

    #[test]
    fn parse_bare_and_explicit_modes_case_insensitive() {
        let s = default_settings();

        let bare = PeekRequest::from_headers(&headers_with(&["peek"]), &s, 30)
            .unwrap()
            .unwrap();
        assert_eq!(bare.mode, PeekMode::Auto);
        assert_eq!(bare.patients, None);
        assert_eq!(bare.effective_wait_secs, 5);
        assert!(!bare.strict);

        let prefix = PeekRequest::from_headers(
            &headers_with(&["PEEK=PREFIX; PATIENTS=42, WAIT=12, handling=STRICT"]),
            &s,
            30,
        )
        .unwrap()
        .unwrap();
        assert_eq!(prefix.mode, PeekMode::Prefix);
        assert_eq!(prefix.patients, Some(42));
        assert_eq!(prefix.effective_wait_secs, 12);
        assert!(prefix.strict);

        let cohort = PeekRequest::from_headers(
            &headers_with(&[
                "return=representation",
                "peek=\"cohort\"; patients=\"50\"",
                "wait=\"7\"",
            ]),
            &s,
            30,
        )
        .unwrap()
        .unwrap();
        assert_eq!(cohort.mode, PeekMode::Cohort);
        assert_eq!(cohort.patients, Some(50));
        assert_eq!(cohort.effective_wait_secs, 7);
    }

    #[test]
    fn first_occurrence_wins_across_prefer_lines() {
        let s = default_settings();
        let req = PeekRequest::from_headers(
            &headers_with(&[
                "peek=prefix; patients=10; patients=99, wait=4",
                "peek=cohort; patients=20, wait=15, handling=lenient",
                "handling=strict",
            ]),
            &s,
            30,
        )
        .unwrap()
        .unwrap();
        assert_eq!(req.mode, PeekMode::Prefix);
        assert_eq!(req.patients, Some(10));
        assert_eq!(req.effective_wait_secs, 4);
        assert!(!req.strict);
    }

    #[test]
    fn wait_without_peek_is_ignored_even_if_zero() {
        let s = default_settings();
        assert!(
            PeekRequest::from_headers(&headers_with(&["wait=0"]), &s, 30)
                .unwrap()
                .is_none()
        );
        assert!(
            PeekRequest::from_headers(&headers_with(&["wait=5, handling=strict"]), &s, 30)
                .unwrap()
                .is_none()
        );
        assert!(!has_peek_preference(&headers_with(&["wait=5"])));
        assert!(has_peek_preference(&headers_with(&[
            "return=minimal",
            "PEEK=prefix"
        ])));
    }

    /// No settings value lets a caller's `wait` reach the point where
    /// `Instant + wait` overflows.
    #[test]
    fn wait_never_exceeds_the_upper_bound_whatever_the_settings() {
        let mut s = default_settings();
        s.max_wait_secs = u64::MAX;
        let req = PeekRequest::from_headers(
            &headers_with(&["peek, wait=18446744073709551615"]),
            &s,
            u64::MAX,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            req.effective_wait_secs,
            crate::config::SOF_PEEK_MAX_WAIT_SECS_LIMIT
        );
        let deadline = Instant::now() + Duration::from_secs(req.effective_wait_secs);
        assert!(deadline > Instant::now());
    }

    #[test]
    fn wait_clamping_and_disabled_and_short_timeout() {
        let mut s = default_settings();
        s.max_wait_secs = 20;

        // Above max_wait_secs -> clamped to 20.
        let req = PeekRequest::from_headers(&headers_with(&["peek, wait=999"]), &s, 60)
            .unwrap()
            .unwrap();
        assert_eq!(req.effective_wait_secs, 20);

        // Above request_timeout - 1 -> clamped to request_timeout - 1.
        let req = PeekRequest::from_headers(&headers_with(&["peek, wait=15"]), &s, 8)
            .unwrap()
            .unwrap();
        assert_eq!(req.effective_wait_secs, 7);

        // Default wait above request_timeout - 1 -> clamped to 1 when timeout is 2.
        let req = PeekRequest::from_headers(&headers_with(&["peek"]), &s, 2)
            .unwrap()
            .unwrap();
        assert_eq!(req.effective_wait_secs, 1);

        // request_timeout < 2 -> peek not applied.
        assert!(
            PeekRequest::from_headers(&headers_with(&["peek"]), &s, 1)
                .unwrap()
                .is_none()
        );

        // Disabled -> ignored even with malformed values.
        s.enabled = false;
        assert!(
            PeekRequest::from_headers(&headers_with(&["peek=bogus, wait=0"]), &s, 30)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn malformed_peek_preferences_return_bad_request() {
        let s = default_settings();
        for bad in [
            "peek=bogus",
            "peek=",
            "peek, wait=0",
            "peek, wait=-5",
            "peek, wait=abc",
            "peek, wait=",
            "peek; patients=0",
            "peek; patients=1001",
            "peek; patients=abc",
            "peek; patients=",
        ] {
            let err = PeekRequest::from_headers(&headers_with(&[bad]), &s, 30)
                .expect_err(&format!("expected 400 for {bad:?}"));
            assert!(
                matches!(err, RestError::BadRequest { .. }),
                "expected BadRequest for {bad:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn validate_peek_limit_bounds() {
        assert_eq!(validate_peek_limit(None).unwrap(), 100);
        assert_eq!(validate_peek_limit(Some(1)).unwrap(), 1);
        assert_eq!(validate_peek_limit(Some(1000)).unwrap(), 1000);
        assert!(matches!(
            validate_peek_limit(Some(0)),
            Err(RestError::BadRequest { .. })
        ));
        assert!(matches!(
            validate_peek_limit(Some(1001)),
            Err(RestError::BadRequest { .. })
        ));
    }

    #[test]
    fn receipt_matrix_end_reached_by_stop_reason() {
        let cases = [
            // (end_reached, stop, expected_basis, expected_fidelity, expected_complete)
            (
                true,
                StopReason::End,
                PeekBasis::All,
                PeekFidelity::Exact,
                true,
            ),
            (
                true,
                StopReason::Rows,
                PeekBasis::All,
                PeekFidelity::Exact,
                false,
            ),
            (
                true,
                StopReason::Scan,
                PeekBasis::Prefix,
                PeekFidelity::Subset,
                false,
            ),
            (
                true,
                StopReason::Time,
                PeekBasis::Prefix,
                PeekFidelity::Subset,
                false,
            ),
            (
                false,
                StopReason::End,
                PeekBasis::Prefix,
                PeekFidelity::Subset,
                false,
            ),
            (
                false,
                StopReason::Rows,
                PeekBasis::Prefix,
                PeekFidelity::Subset,
                false,
            ),
            (
                false,
                StopReason::Scan,
                PeekBasis::Prefix,
                PeekFidelity::Subset,
                false,
            ),
            (
                false,
                StopReason::Time,
                PeekBasis::Prefix,
                PeekFidelity::Subset,
                false,
            ),
        ];

        for (end_reached, stop, basis, fidelity, complete) in cases {
            let r = PeekReceipt::compute(end_reached, stop, 10, 256, 41, 5);
            assert_eq!(r.basis, basis, "end_reached={end_reached} stop={stop:?}");
            assert_eq!(
                r.fidelity, fidelity,
                "end_reached={end_reached} stop={stop:?}"
            );
            assert_eq!(
                r.complete, complete,
                "end_reached={end_reached} stop={stop:?}"
            );
        }
    }

    #[test]
    fn rfc8941_receipt_serialization() {
        let r = PeekReceipt::compute(false, StopReason::Rows, 100, 256, 41, 5);
        assert_eq!(
            r.to_rfc8941(),
            "complete=?0, stop=rows, basis=prefix, fidelity=subset, rows=100, resources=256, elapsed-ms=41"
        );
        assert_eq!(r.preference_applied_value(), "peek=prefix, wait=5");

        let complete = PeekReceipt::compute(true, StopReason::End, 12, 12, 3, 5);
        assert_eq!(
            complete.to_rfc8941(),
            "complete=?1, stop=end, basis=all, fidelity=exact, rows=12, resources=12, elapsed-ms=3"
        );
    }

    #[test]
    fn quoted_strings_with_commas_and_semicolons_parse_cleanly() {
        let s = default_settings();
        let req = PeekRequest::from_headers(
            &headers_with(&["other=\"a,b;c\", peek=prefix; note=\"x;y\", wait=3"]),
            &s,
            30,
        )
        .unwrap()
        .unwrap();
        assert_eq!(req.mode, PeekMode::Prefix);
        assert_eq!(req.effective_wait_secs, 3);
    }

    #[tokio::test]
    async fn prefix_peek_honors_runner_max_slice_page() {
        use helios_persistence::core::sof_runner::{PageBound, RowStream, SofRunner};
        use helios_persistence::tenant::{TenantId, TenantPermissions};
        use serde_json::json;
        use std::sync::{Arc, Mutex};

        struct CappedRunner {
            cap: usize,
            requested_maxes: Arc<Mutex<Vec<usize>>>,
        }

        #[async_trait::async_trait]
        impl SofRunner for CappedRunner {
            fn runner_name(&self) -> &'static str {
                "capped"
            }

            fn supports_slices(&self) -> bool {
                true
            }

            fn max_slice_page(&self, _view_definition: &Value) -> Option<usize> {
                Some(self.cap)
            }

            async fn peek_page_bound(
                &self,
                _tenant: &TenantContext,
                _resource_type: &str,
                after: &str,
                max: usize,
            ) -> Result<PageBound, SofError> {
                let mut seen = self.requested_maxes.lock().unwrap();
                seen.push(max);
                let page_idx = seen.len();
                let next_cursor = format!("c{page_idx:04}");
                assert!(after.is_empty() || next_cursor.as_str() > after);
                Ok(PageBound {
                    count: max,
                    through: Some(next_cursor),
                    has_more: page_idx < 4,
                })
            }

            async fn run_view(
                &self,
                _tenant: &TenantContext,
                _view_definition: Value,
                _filters: ViewFilters,
            ) -> Result<RowStream, SofError> {
                Ok(Box::pin(futures::stream::empty()))
            }
        }

        let requested = Arc::new(Mutex::new(Vec::new()));
        let runner = CappedRunner {
            cap: 1024,
            requested_maxes: Arc::clone(&requested),
        };
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"name": "id", "path": "id"}]}]
        });

        let outcome = run_prefix_peek(
            &runner,
            &tenant,
            &view,
            &ViewFilters::default(),
            100,
            Instant::now(),
            5,
            10_000,
            256,
        )
        .await
        .expect("peek ok");

        assert_eq!(outcome.receipt.stop, StopReason::End);
        assert_eq!(*requested.lock().unwrap(), vec![256, 1024, 1024, 1024]);
    }

    #[tokio::test]
    async fn invalid_view_with_exhausted_budget_still_returns_validation_error() {
        use helios_persistence::core::sof_runner::{PageBound, RowStream, SofRunner};
        use helios_persistence::tenant::{TenantId, TenantPermissions};
        use serde_json::json;

        struct RejectingRunner;

        #[async_trait::async_trait]
        impl SofRunner for RejectingRunner {
            fn runner_name(&self) -> &'static str {
                "rejecting"
            }

            fn supports_slices(&self) -> bool {
                true
            }

            async fn peek_page_bound(
                &self,
                _tenant: &TenantContext,
                _resource_type: &str,
                _after: &str,
                _max: usize,
            ) -> Result<PageBound, SofError> {
                panic!("peek_page_bound must not run before validation");
            }

            async fn run_view(
                &self,
                _tenant: &TenantContext,
                _view_definition: Value,
                _filters: ViewFilters,
            ) -> Result<RowStream, SofError> {
                Err(SofError::InvalidViewDefinition("bad path".to_string()))
            }
        }

        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"name": "x", "path": "invalid((("}]}]
        });
        let expired_entry = Instant::now() - Duration::from_secs(10);
        let err = run_prefix_peek(
            &RejectingRunner,
            &tenant,
            &view,
            &ViewFilters::default(),
            100,
            expired_entry,
            1,
            10_000,
            256,
        )
        .await
        .expect_err("invalid view must fail even when setup exhausted the budget");
        assert!(matches!(err, SofError::InvalidViewDefinition(_)));
    }

    #[tokio::test]
    async fn stalled_empty_type_validation_returns_stop_time_incomplete() {
        use helios_persistence::core::sof_runner::{PageBound, RowStream, SofRunner};
        use helios_persistence::tenant::{TenantId, TenantPermissions};
        use serde_json::json;

        struct StallingValidationRunner;

        #[async_trait::async_trait]
        impl SofRunner for StallingValidationRunner {
            fn runner_name(&self) -> &'static str {
                "stalling"
            }

            fn supports_slices(&self) -> bool {
                true
            }

            async fn peek_page_bound(
                &self,
                _tenant: &TenantContext,
                _resource_type: &str,
                _after: &str,
                _max: usize,
            ) -> Result<PageBound, SofError> {
                Ok(PageBound {
                    count: 0,
                    through: None,
                    has_more: false,
                })
            }

            async fn run_view(
                &self,
                _tenant: &TenantContext,
                _view_definition: Value,
                _filters: ViewFilters,
            ) -> Result<RowStream, SofError> {
                Ok(Box::pin(futures::stream::pending()))
            }
        }

        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"name": "id", "path": "id"}]}]
        });
        let expired_entry = Instant::now() - Duration::from_secs(10);
        let outcome = run_prefix_peek(
            &StallingValidationRunner,
            &tenant,
            &view,
            &ViewFilters::default(),
            100,
            expired_entry,
            1,
            10_000,
            256,
        )
        .await
        .expect("stalled validation returns 200 stop=time");
        assert_eq!(outcome.receipt.stop, StopReason::Time);
        assert!(!outcome.receipt.complete);
        assert_eq!(outcome.receipt.basis, PeekBasis::Prefix);
        assert_eq!(outcome.receipt.fidelity, PeekFidelity::Subset);
    }

    #[tokio::test]
    async fn max_resources_zero_and_truncated_empty_bound_return_stop_scan() {
        use helios_persistence::core::sof_runner::{PageBound, RowStream, SofRunner};
        use helios_persistence::tenant::{TenantId, TenantPermissions};
        use serde_json::json;

        struct TruncatedNoneBoundRunner;

        #[async_trait::async_trait]
        impl SofRunner for TruncatedNoneBoundRunner {
            fn runner_name(&self) -> &'static str {
                "trunc-none"
            }

            fn supports_slices(&self) -> bool {
                true
            }

            async fn peek_page_bound(
                &self,
                _tenant: &TenantContext,
                _resource_type: &str,
                _after: &str,
                _max: usize,
            ) -> Result<PageBound, SofError> {
                Ok(PageBound {
                    count: 0,
                    through: None,
                    has_more: true,
                })
            }

            async fn run_view(
                &self,
                _tenant: &TenantContext,
                _view_definition: Value,
                _filters: ViewFilters,
            ) -> Result<RowStream, SofError> {
                Ok(Box::pin(futures::stream::empty()))
            }
        }

        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"name": "id", "path": "id"}]}]
        });

        let zero_cap = run_prefix_peek(
            &TruncatedNoneBoundRunner,
            &tenant,
            &view,
            &ViewFilters::default(),
            100,
            Instant::now(),
            5,
            0,
            256,
        )
        .await
        .expect("max_resources=0 ok");
        assert_eq!(zero_cap.receipt.stop, StopReason::Scan);
        assert!(!zero_cap.receipt.complete);
        assert_eq!(zero_cap.receipt.basis, PeekBasis::Prefix);

        let trunc = run_prefix_peek(
            &TruncatedNoneBoundRunner,
            &tenant,
            &view,
            &ViewFilters::default(),
            100,
            Instant::now(),
            5,
            100,
            256,
        )
        .await
        .expect("truncated empty bound ok");
        assert_eq!(trunc.receipt.stop, StopReason::Scan);
        assert!(!trunc.receipt.complete);
        assert_eq!(trunc.receipt.basis, PeekBasis::Prefix);
    }

    #[tokio::test]
    async fn resolve_view_reports_basis_per_reach_but_incomplete_and_subset() {
        use helios_persistence::core::sof_runner::{PageBound, RowStream, SofRunner};
        use helios_persistence::tenant::{TenantId, TenantPermissions};
        use serde_json::json;

        assert!(!view_uses_resolve(&json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "description": "Mentions resolve() only in prose",
            "select": [{"column": [{"name": "id", "path": "id"}]}]
        })));
        for view_with_resolve in [
            json!({"select": [{"column": [{"name": "p", "path": "subject.resolve().id"}]}]}),
            json!({"select": [{"column": [{"name": "p", "path": "subject.resolve ().id"}]}]}),
            json!({"select": [{"column": [{"name": "p", "path": "subject.resolve\t(\n).id"}]}]}),
            json!({"select": [{"column": [{"name": "p", "path": "link.other.resolve /* c */ ().id"}]}]}),
            json!({"select": [{"column": [{"name": "p", "path": "subject.`resolve`().id"}]}]}),
            json!({"select": [{"column": [{"name": "p", "path": "subject.`resolve` ( ).id"}]}]}),
            json!({"select": [{"column": [{"name": "p", "path": "subject.`\\u0072esolve`().id"}]}]}),
            json!({"select": [{"column": [{"name": "p", "path": "subject.`any_escaped_ident`().id"}]}]}),
            json!({"select": [{"forEach": "subject.resolve()", "column": [{"name": "id", "path": "id"}]}]}),
            json!({"select": [{"forEachOrNull": "subject.resolve()", "column": [{"name": "id", "path": "id"}]}]}),
            json!({"select": [{"repeat": ["item.resolve()"], "column": [{"name": "id", "path": "id"}]}]}),
            json!({"where": [{"path": "subject.resolve().active = true"}], "select": [{"column": [{"name": "id", "path": "id"}]}]}),
        ] {
            assert!(
                view_uses_resolve(&view_with_resolve),
                "expected resolve() detection for {view_with_resolve}"
            );
        }

        struct SinglePageRunner;

        #[async_trait::async_trait]
        impl SofRunner for SinglePageRunner {
            fn runner_name(&self) -> &'static str {
                "single"
            }

            fn supports_slices(&self) -> bool {
                true
            }

            async fn peek_page_bound(
                &self,
                _tenant: &TenantContext,
                _resource_type: &str,
                _after: &str,
                _max: usize,
            ) -> Result<PageBound, SofError> {
                Ok(PageBound {
                    count: 2,
                    through: Some("o2".to_string()),
                    has_more: false,
                })
            }

            async fn run_view(
                &self,
                _tenant: &TenantContext,
                _view_definition: Value,
                filters: ViewFilters,
            ) -> Result<RowStream, SofError> {
                match filters.slice {
                    Some(ViewSlice::Range { after, through }) if after == through => {
                        Ok(Box::pin(futures::stream::empty()))
                    }
                    _ => Ok(Box::pin(futures::stream::iter(vec![
                        Ok(json!({"id": "o1"})),
                        Ok(json!({"id": "o2"})),
                    ]))),
                }
            }
        }

        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "select": [{"column": [
                {"name": "id", "path": "id"},
                {"name": "pat", "path": "subject.resolve().id"}
            ]}]
        });

        let outcome = run_prefix_peek(
            &SinglePageRunner,
            &tenant,
            &view,
            &ViewFilters::default(),
            100,
            Instant::now(),
            5,
            10_000,
            256,
        )
        .await
        .expect("peek ok");

        assert_eq!(outcome.receipt.stop, StopReason::End);
        assert_eq!(outcome.receipt.basis, PeekBasis::All);
        assert_eq!(outcome.receipt.fidelity, PeekFidelity::Subset);
        assert!(!outcome.receipt.complete);
        assert!(
            outcome
                .receipt
                .to_rfc8941()
                .starts_with("complete=?0, stop=end, basis=all, fidelity=subset")
        );
    }

    #[test]
    fn library_receipt_matrix_and_preference_applied() {
        let base = LibraryReceiptInput {
            all_leaves_whole: true,
            stop: StopReason::End,
            monotone: true,
            volatile: false,
            uses_resolve: false,
            embedded_sql_view: false,
            multi_relation: false,
            applied_mode: AppliedPeekMode::Prefix,
            rows: 5,
            resources: 10,
            elapsed_ms: 12,
            effective_wait_secs: 5,
        };

        // Whole + End + pure -> exact, complete=?1, no joins key.
        let r = PeekReceipt::compute_library(base);
        assert!(r.complete);
        assert_eq!(r.basis, PeekBasis::All);
        assert_eq!(r.fidelity, PeekFidelity::Exact);
        assert_eq!(r.joins, None);
        assert_eq!(r.preference_applied_value(), "peek=prefix, wait=5");

        // Whole + Time -> basis=prefix, complete=?0.
        let r_time = PeekReceipt::compute_library(LibraryReceiptInput {
            stop: StopReason::Time,
            multi_relation: true,
            ..base
        });
        assert!(!r_time.complete);
        assert_eq!(r_time.basis, PeekBasis::Prefix);
        assert_eq!(r_time.fidelity, PeekFidelity::Subset);
        assert_eq!(r_time.joins, Some(PeekJoins::Unaligned));
        assert!(r_time.to_rfc8941().contains("joins=unaligned"));

        // Whole + Scan -> basis=prefix, complete=?0.
        let r_scan = PeekReceipt::compute_library(LibraryReceiptInput {
            stop: StopReason::Scan,
            monotone: false,
            ..base
        });
        assert!(!r_scan.complete);
        assert_eq!(r_scan.basis, PeekBasis::Prefix);
        assert_eq!(r_scan.fidelity, PeekFidelity::Estimate);

        // Volatile forces complete=?0, fidelity=estimate even when whole+end.
        let r_vol = PeekReceipt::compute_library(LibraryReceiptInput {
            volatile: true,
            ..base
        });
        assert!(!r_vol.complete);
        assert_eq!(r_vol.basis, PeekBasis::All);
        assert_eq!(r_vol.fidelity, PeekFidelity::Estimate);

        // resolve() leaf forces complete=?0, fidelity=estimate even when whole+end.
        let r_res = PeekReceipt::compute_library(LibraryReceiptInput {
            uses_resolve: true,
            ..base
        });
        assert!(!r_res.complete);
        assert_eq!(r_res.basis, PeekBasis::All);
        assert_eq!(r_res.fidelity, PeekFidelity::Estimate);

        // Cohort applied_mode renders Preference-Applied: peek=cohort.
        let r_cohort = PeekReceipt::compute_library(LibraryReceiptInput {
            applied_mode: AppliedPeekMode::Cohort,
            ..base
        });
        assert_eq!(r_cohort.preference_applied_value(), "peek=cohort, wait=5");

        // R4: Embedded SQL View under partial slice reports estimate, while whole+end stays exact.
        let r_esv_partial = PeekReceipt::compute_library(LibraryReceiptInput {
            all_leaves_whole: false,
            stop: StopReason::Scan,
            embedded_sql_view: true,
            ..base
        });
        assert_eq!(r_esv_partial.basis, PeekBasis::Prefix);
        assert_eq!(r_esv_partial.fidelity, PeekFidelity::Estimate);
        let r_esv_whole = PeekReceipt::compute_library(LibraryReceiptInput {
            embedded_sql_view: true,
            ..base
        });
        assert_eq!(r_esv_whole.basis, PeekBasis::All);
        assert_eq!(r_esv_whole.fidelity, PeekFidelity::Exact);
    }

    #[test]
    fn single_label_query_over_terminology_node_is_not_row_wise() {
        use super::super::graph::Edge;
        use helios_sof::sqlquery::{TerminologyKind, TerminologyRelation};

        let plan = GraphPlan {
            nodes: vec![PlanNode::Terminology {
                internal_name: "__sof_node_0".to_string(),
                relation: TerminologyRelation {
                    kind: TerminologyKind::ValueSet,
                    rows: Vec::new(),
                },
                name: "http://example.org/ValueSet/test".to_string(),
            }],
            dependencies: Vec::new(),
            subject_edges: vec![Edge {
                label: "vs".to_string(),
                target_internal_name: "__sof_node_0".to_string(),
            }],
        };

        let shape = classify_library_plan(&plan, "SELECT * FROM vs", NativeDialect::Sqlite);
        assert!(!shape.row_wise, "terminology node must never be row_wise");
        assert!(shape.monotone);
        assert!(!shape.multi_relation);
    }

    fn simple_leaf_view(resource: &str, name: &str) -> Value {
        serde_json::json!({
            "resourceType": "ViewDefinition",
            "name": name,
            "resource": resource,
            "status": "active",
            "select": [{"column": [{"name": "id", "path": "id", "type": "id"}]}]
        })
    }

    #[tokio::test]
    async fn embedded_mock_shared_deadline_across_slow_leaves_bounds_wall_time() {
        use super::super::graph::Edge;
        use helios_persistence::core::sof_runner::RowStream;
        use helios_persistence::tenant::{TenantId, TenantPermissions};
        use serde_json::json;

        struct SlowEmbeddedRunner;

        #[async_trait::async_trait]
        impl SofRunner for SlowEmbeddedRunner {
            fn runner_name(&self) -> &'static str {
                "slow-embedded-mock"
            }
            fn supports_slices(&self) -> bool {
                true
            }
            async fn peek_page_bound(
                &self,
                _tenant: &TenantContext,
                _resource_type: &str,
                _after: &str,
                _max: usize,
            ) -> Result<PageBound, SofError> {
                Ok(PageBound {
                    count: 2,
                    through: Some("id-2".to_string()),
                    has_more: false,
                })
            }
            async fn run_view(
                &self,
                _tenant: &TenantContext,
                _view_definition: Value,
                filters: ViewFilters,
            ) -> Result<RowStream, SofError> {
                // Empty validation slice returns immediately.
                if let Some(ViewSlice::Range { after, through }) = &filters.slice
                    && after == through
                {
                    return Ok(Box::pin(futures::stream::empty()));
                }
                // Each of the two leaves takes 700 ms; with wait=1 s (budget
                // 750 ms), the shared deadline must stop the second leaf so
                // total wall time stays well within wait + 0.5 s (1.5 s).
                Ok(Box::pin(futures::stream::once(async {
                    tokio::time::sleep(Duration::from_millis(700)).await;
                    Ok(json!({"id": "id-1"}))
                })))
            }
        }

        let runner: Arc<dyn SofRunner> = Arc::new(SlowEmbeddedRunner);
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let plan = GraphPlan {
            nodes: vec![
                PlanNode::Leaf {
                    internal_name: "__sof_node_0".to_string(),
                    view: simple_leaf_view("Patient", "pts"),
                },
                PlanNode::Leaf {
                    internal_name: "__sof_node_1".to_string(),
                    view: simple_leaf_view("Observation", "obs"),
                },
            ],
            dependencies: Vec::new(),
            subject_edges: vec![
                Edge {
                    label: "pts".to_string(),
                    target_internal_name: "__sof_node_0".to_string(),
                },
                Edge {
                    label: "obs".to_string(),
                    target_internal_name: "__sof_node_1".to_string(),
                },
            ],
        };

        let entry = Instant::now();
        let materialized = AtomicUsize::new(0);
        let outcome = run_library_prefix_peek(
            &runner,
            &tenant,
            &ViewFilters::default(),
            &plan,
            "SELECT pts.id AS pid, obs.id AS oid FROM pts JOIN obs ON pts.id = obs.id",
            &[],
            LibraryPeekConfig {
                limit: 100,
                config_max_rows: 100_000,
                max_source_rows_per_vd: 1_000_000,
                entry,
                effective_wait_secs: 1,
                max_resources: 50_000,
                first_page_size: 256,
            },
            &materialized,
        )
        .await
        .expect("peek must return 200 timeout outcome, not error");

        let elapsed = entry.elapsed();
        assert!(
            elapsed <= Duration::from_millis(1500),
            "shared deadline across slow leaves must finish within wait + 0.5 s, took {elapsed:?}"
        );
        assert_eq!(outcome.receipt.stop, StopReason::Time);
        assert_eq!(outcome.receipt.basis, PeekBasis::Prefix);
        assert_eq!(outcome.receipt.joins, Some(PeekJoins::Unaligned));
        assert!(!outcome.receipt.complete);
        assert_eq!(outcome.result.columns, vec!["pid", "oid"]);
        assert!(outcome.result.rows.is_empty());
    }

    #[tokio::test]
    async fn embedded_mock_max_slice_page_clamps_oneshot_leaf_to_scan() {
        use super::super::graph::Edge;
        use helios_persistence::core::sof_runner::RowStream;
        use helios_persistence::tenant::{TenantId, TenantPermissions};
        use serde_json::json;

        struct CappedUnionRunner;

        #[async_trait::async_trait]
        impl SofRunner for CappedUnionRunner {
            fn runner_name(&self) -> &'static str {
                "capped-union-mock"
            }
            fn supports_slices(&self) -> bool {
                true
            }
            fn max_slice_page(&self, _view_definition: &Value) -> Option<usize> {
                Some(3)
            }
            async fn peek_page_bound(
                &self,
                _tenant: &TenantContext,
                _resource_type: &str,
                _after: &str,
                max: usize,
            ) -> Result<PageBound, SofError> {
                assert!(max <= 3, "want={max} exceeded max_slice_page=3");
                Ok(PageBound {
                    count: max,
                    through: Some(format!("p-{max}")),
                    has_more: true,
                })
            }
            async fn run_view(
                &self,
                _tenant: &TenantContext,
                _view_definition: Value,
                filters: ViewFilters,
            ) -> Result<RowStream, SofError> {
                if let Some(ViewSlice::Range { after, through }) = &filters.slice
                    && after == through
                {
                    return Ok(Box::pin(futures::stream::empty()));
                }
                Ok(Box::pin(futures::stream::iter(vec![
                    Ok(json!({"id": "p-1"})),
                    Ok(json!({"id": "p-2"})),
                    Ok(json!({"id": "p-3"})),
                ])))
            }
        }

        let runner: Arc<dyn SofRunner> = Arc::new(CappedUnionRunner);
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let plan = GraphPlan {
            nodes: vec![PlanNode::Leaf {
                internal_name: "__sof_node_0".to_string(),
                view: simple_leaf_view("Patient", "pts"),
            }],
            dependencies: Vec::new(),
            subject_edges: vec![Edge {
                label: "pts".to_string(),
                target_internal_name: "__sof_node_0".to_string(),
            }],
        };

        let materialized = AtomicUsize::new(0);
        let outcome = run_library_prefix_peek(
            &runner,
            &tenant,
            &ViewFilters::default(),
            &plan,
            "SELECT count(*) AS n FROM pts",
            &[],
            LibraryPeekConfig {
                limit: 100,
                config_max_rows: 100_000,
                max_source_rows_per_vd: 1_000_000,
                entry: Instant::now(),
                effective_wait_secs: 5,
                max_resources: 50_000,
                first_page_size: 256,
            },
            &materialized,
        )
        .await
        .expect("peek ok");

        assert_eq!(outcome.receipt.stop, StopReason::Scan);
        assert_eq!(outcome.receipt.basis, PeekBasis::Prefix);
        assert_eq!(outcome.receipt.fidelity, PeekFidelity::Estimate);
        assert!(!outcome.receipt.complete);
        assert_eq!(outcome.receipt.resources, 3);
        assert_eq!(outcome.result.rows, vec![vec![Some(json!(3))]]);
    }

    #[tokio::test]
    async fn embedded_mock_max_source_rows_per_vd_maps_to_stop_scan() {
        use super::super::graph::Edge;
        use helios_persistence::core::sof_runner::RowStream;
        use helios_persistence::tenant::{TenantId, TenantPermissions};
        use serde_json::json;

        struct ExpandingLeafRunner;

        #[async_trait::async_trait]
        impl SofRunner for ExpandingLeafRunner {
            fn runner_name(&self) -> &'static str {
                "expanding-leaf-mock"
            }
            fn supports_slices(&self) -> bool {
                true
            }
            async fn peek_page_bound(
                &self,
                _tenant: &TenantContext,
                _resource_type: &str,
                _after: &str,
                _max: usize,
            ) -> Result<PageBound, SofError> {
                Ok(PageBound {
                    count: 2,
                    through: Some("p-2".to_string()),
                    has_more: false,
                })
            }
            async fn run_view(
                &self,
                _tenant: &TenantContext,
                _view_definition: Value,
                filters: ViewFilters,
            ) -> Result<RowStream, SofError> {
                if let Some(ViewSlice::Range { after, through }) = &filters.slice
                    && after == through
                {
                    return Ok(Box::pin(futures::stream::empty()));
                }
                // Emit 5 rows from 2 resources -> exceeds max_source_rows_per_vd = 3.
                Ok(Box::pin(futures::stream::iter(
                    (0..5).map(|i| Ok(json!({"id": format!("r-{i}")}))),
                )))
            }
        }

        let runner: Arc<dyn SofRunner> = Arc::new(ExpandingLeafRunner);
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let plan = GraphPlan {
            nodes: vec![PlanNode::Leaf {
                internal_name: "__sof_node_0".to_string(),
                view: simple_leaf_view("Patient", "pts"),
            }],
            dependencies: Vec::new(),
            subject_edges: vec![Edge {
                label: "pts".to_string(),
                target_internal_name: "__sof_node_0".to_string(),
            }],
        };

        let materialized = AtomicUsize::new(0);
        let outcome = run_library_prefix_peek(
            &runner,
            &tenant,
            &ViewFilters::default(),
            &plan,
            "SELECT count(*) AS n FROM pts",
            &[],
            LibraryPeekConfig {
                limit: 100,
                config_max_rows: 100_000,
                max_source_rows_per_vd: 3,
                entry: Instant::now(),
                effective_wait_secs: 5,
                max_resources: 50_000,
                first_page_size: 256,
            },
            &materialized,
        )
        .await
        .expect("DependencyRowCapExceeded must map to stop=scan under peek");

        assert_eq!(outcome.receipt.stop, StopReason::Scan);
        assert_eq!(outcome.receipt.basis, PeekBasis::Prefix);
        assert_eq!(outcome.receipt.fidelity, PeekFidelity::Estimate);
        assert!(!outcome.receipt.complete);
        assert!(outcome.result.rows.is_empty());
        assert_eq!(outcome.result.columns, vec!["n"]);
    }

    #[tokio::test]
    async fn embedded_mock_oneshot_timeout_after_earlier_rung_keeps_earlier_rung() {
        use super::super::graph::Edge;
        use helios_persistence::core::sof_runner::RowStream;
        use helios_persistence::tenant::{TenantId, TenantPermissions};
        use serde_json::json;

        struct RungTimeoutRunner;

        #[async_trait::async_trait]
        impl SofRunner for RungTimeoutRunner {
            fn runner_name(&self) -> &'static str {
                "rung-timeout-mock"
            }
            fn supports_slices(&self) -> bool {
                true
            }
            async fn peek_page_bound(
                &self,
                _tenant: &TenantContext,
                _resource_type: &str,
                _after: &str,
                max: usize,
            ) -> Result<PageBound, SofError> {
                Ok(PageBound {
                    count: max.min(20),
                    through: Some(format!("p-{:02}", max.min(20))),
                    has_more: max < 20,
                })
            }
            async fn run_view(
                &self,
                _tenant: &TenantContext,
                _view_definition: Value,
                filters: ViewFilters,
            ) -> Result<RowStream, SofError> {
                match &filters.slice {
                    Some(ViewSlice::Range { after, through }) if after == through => {
                        Ok(Box::pin(futures::stream::empty()))
                    }
                    Some(ViewSlice::Range { through, .. }) if through == "p-02" => {
                        // Rung 1 completes immediately with 2 rows.
                        Ok(Box::pin(futures::stream::iter(vec![
                            Ok(json!({"id": "p-01"})),
                            Ok(json!({"id": "p-02"})),
                        ])))
                    }
                    _ => {
                        // Rung 2 stalls past the 1 s deadline.
                        Ok(Box::pin(futures::stream::once(async {
                            tokio::time::sleep(Duration::from_secs(5)).await;
                            Ok(json!({"id": "p-01"}))
                        })))
                    }
                }
            }
        }

        let runner: Arc<dyn SofRunner> = Arc::new(RungTimeoutRunner);
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let plan = GraphPlan {
            nodes: vec![PlanNode::Leaf {
                internal_name: "__sof_node_0".to_string(),
                view: simple_leaf_view("Patient", "pts"),
            }],
            dependencies: Vec::new(),
            subject_edges: vec![Edge {
                label: "pts".to_string(),
                target_internal_name: "__sof_node_0".to_string(),
            }],
        };

        let entry = Instant::now();
        let materialized = AtomicUsize::new(0);
        let outcome = run_library_prefix_peek(
            &runner,
            &tenant,
            &ViewFilters::default(),
            &plan,
            "SELECT count(*) AS n FROM pts",
            &[],
            LibraryPeekConfig {
                limit: 100,
                config_max_rows: 100_000,
                max_source_rows_per_vd: 1_000_000,
                entry,
                effective_wait_secs: 1,
                max_resources: 50_000,
                first_page_size: 2,
            },
            &materialized,
        )
        .await
        .expect("peek ok");

        assert!(entry.elapsed() <= Duration::from_millis(1500));
        assert_eq!(outcome.receipt.stop, StopReason::Time);
        assert_eq!(outcome.receipt.basis, PeekBasis::Prefix);
        assert_eq!(outcome.receipt.fidelity, PeekFidelity::Estimate);
        assert!(!outcome.receipt.complete);
        assert_eq!(outcome.receipt.resources, 2);
        assert_eq!(outcome.result.rows, vec![vec![Some(json!(2))]]);
    }

    /// R9 & R12: `PlanNode::SqlView` forces OneShot, propagates non-monotone /
    /// volatile flags and relation-use weights, and `PlanNode::Terminology`
    /// counts as 1 relation use.
    #[test]
    fn sql_view_and_terminology_classification_propagates_flags_and_weights() {
        use super::super::graph::Edge;
        use helios_sof::sqlquery::{TerminologyKind, TerminologyRelation};

        let plan = GraphPlan {
            nodes: vec![
                PlanNode::Leaf {
                    internal_name: "__sof_node_0".to_string(),
                    view: simple_leaf_view("Patient", "pts"),
                },
                PlanNode::SqlView {
                    internal_name: "__sof_node_1".to_string(),
                    sql: "SELECT id FROM pts".to_string(),
                    edges: vec![Edge {
                        label: "pts".to_string(),
                        target_internal_name: "__sof_node_0".to_string(),
                    }],
                    name: "v_pts".to_string(),
                },
            ],
            dependencies: Vec::new(),
            subject_edges: vec![Edge {
                label: "v_pts".to_string(),
                target_internal_name: "__sof_node_1".to_string(),
            }],
        };

        // Pure SqlView still forces row_wise = false (OneShot), has_sql_view = true.
        let pure = classify_library_plan(&plan, "SELECT id FROM v_pts", NativeDialect::Sqlite);
        assert!(!pure.row_wise);
        assert!(pure.has_sql_view);
        assert!(pure.monotone);
        assert!(!pure.volatile);
        assert!(!pure.multi_relation);

        // Self-joining a SqlView propagates its weight (1 + 1 = 2 -> multi_relation).
        let self_join = classify_library_plan(
            &plan,
            "SELECT a.id FROM v_pts a INNER JOIN v_pts b ON a.id = b.id",
            NativeDialect::Sqlite,
        );
        assert!(self_join.multi_relation);

        // Non-monotone + volatile interior SqlView propagates to the plan shape.
        let agg_vol_plan = GraphPlan {
            nodes: vec![
                PlanNode::Leaf {
                    internal_name: "__sof_node_0".to_string(),
                    view: simple_leaf_view("Patient", "pts"),
                },
                PlanNode::SqlView {
                    internal_name: "__sof_node_1".to_string(),
                    sql: "SELECT id, count(*) AS n, datetime('now') AS ts FROM pts GROUP BY id"
                        .to_string(),
                    edges: vec![Edge {
                        label: "pts".to_string(),
                        target_internal_name: "__sof_node_0".to_string(),
                    }],
                    name: "v_agg".to_string(),
                },
            ],
            dependencies: Vec::new(),
            subject_edges: vec![Edge {
                label: "v_agg".to_string(),
                target_internal_name: "__sof_node_1".to_string(),
            }],
        };
        let agg_vol = classify_library_plan(
            &agg_vol_plan,
            "SELECT id, n FROM v_agg",
            NativeDialect::Sqlite,
        );
        assert!(!agg_vol.row_wise);
        assert!(agg_vol.has_sql_view);
        assert!(!agg_vol.monotone);
        assert!(agg_vol.volatile);

        // R9: Terminology relation counts as 1 use, so Leaf + Terminology join is multi_relation.
        let term_join_plan = GraphPlan {
            nodes: vec![
                PlanNode::Leaf {
                    internal_name: "__sof_node_0".to_string(),
                    view: simple_leaf_view("Patient", "pts"),
                },
                PlanNode::Terminology {
                    internal_name: "__sof_node_1".to_string(),
                    relation: TerminologyRelation {
                        kind: TerminologyKind::ValueSet,
                        rows: Vec::new(),
                    },
                    name: "http://example.org/ValueSet/test".to_string(),
                },
            ],
            dependencies: Vec::new(),
            subject_edges: vec![
                Edge {
                    label: "pts".to_string(),
                    target_internal_name: "__sof_node_0".to_string(),
                },
                Edge {
                    label: "vs".to_string(),
                    target_internal_name: "__sof_node_1".to_string(),
                },
            ],
        };
        let term_join = classify_library_plan(
            &term_join_plan,
            "SELECT p.id FROM pts p INNER JOIN vs ON p.id = vs.code",
            NativeDialect::Sqlite,
        );
        assert!(term_join.multi_relation);
    }

    /// R4 & R11: Embedded SQL View under a partial slice reports `fidelity=estimate`,
    /// `max_resources=0` in OneShot fails closed as `stop=scan, rows=0`, and an
    /// empty-type leaf fails closed with `SqlQueryError::Internal`.
    #[tokio::test]
    async fn embedded_sql_view_partial_slice_and_fail_closed_edges() {
        use super::super::graph::Edge;
        use helios_persistence::core::sof_runner::RowStream;
        use helios_persistence::tenant::{TenantId, TenantPermissions};
        use serde_json::json;

        struct PartialEmbeddedRunner;

        #[async_trait::async_trait]
        impl SofRunner for PartialEmbeddedRunner {
            fn runner_name(&self) -> &'static str {
                "partial-embedded-mock"
            }
            fn supports_slices(&self) -> bool {
                true
            }
            async fn peek_page_bound(
                &self,
                _tenant: &TenantContext,
                _resource_type: &str,
                _after: &str,
                max: usize,
            ) -> Result<PageBound, SofError> {
                Ok(PageBound {
                    count: max.min(10),
                    through: Some(format!("p-{:02}", max.min(10))),
                    has_more: max < 10,
                })
            }
            async fn run_view(
                &self,
                _tenant: &TenantContext,
                _view_definition: Value,
                filters: ViewFilters,
            ) -> Result<RowStream, SofError> {
                if let Some(ViewSlice::Range { after, through }) = &filters.slice
                    && after == through
                {
                    return Ok(Box::pin(futures::stream::empty()));
                }
                Ok(Box::pin(futures::stream::iter(vec![
                    Ok(json!({"id": "p-01"})),
                    Ok(json!({"id": "p-02"})),
                ])))
            }
        }

        let runner: Arc<dyn SofRunner> = Arc::new(PartialEmbeddedRunner);
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let sql_view_plan = GraphPlan {
            nodes: vec![
                PlanNode::Leaf {
                    internal_name: "__sof_node_0".to_string(),
                    view: simple_leaf_view("Patient", "pts"),
                },
                PlanNode::SqlView {
                    internal_name: "__sof_node_1".to_string(),
                    sql: "SELECT id FROM pts".to_string(),
                    edges: vec![Edge {
                        label: "pts".to_string(),
                        target_internal_name: "__sof_node_0".to_string(),
                    }],
                    name: "v_pts".to_string(),
                },
            ],
            dependencies: Vec::new(),
            subject_edges: vec![Edge {
                label: "v_pts".to_string(),
                target_internal_name: "__sof_node_1".to_string(),
            }],
        };

        // R4: Embedded SqlView with partial slice (max_resources=2 < 10) -> fidelity=estimate.
        let materialized = AtomicUsize::new(0);
        let partial = run_library_prefix_peek(
            &runner,
            &tenant,
            &ViewFilters::default(),
            &sql_view_plan,
            "SELECT id FROM v_pts",
            &[],
            LibraryPeekConfig {
                limit: 100,
                config_max_rows: 100_000,
                max_source_rows_per_vd: 1_000_000,
                entry: Instant::now(),
                effective_wait_secs: 5,
                max_resources: 2,
                first_page_size: 2,
            },
            &materialized,
        )
        .await
        .expect("partial embedded sql view peek ok");
        assert_eq!(partial.receipt.stop, StopReason::Scan);
        assert_eq!(partial.receipt.basis, PeekBasis::Prefix);
        assert_eq!(partial.receipt.fidelity, PeekFidelity::Estimate);
        assert!(!partial.receipt.complete);

        // R11: OneShot with max_resources=0 -> stop=scan, rows=0, not whole.
        let zero_cap = run_library_prefix_peek(
            &runner,
            &tenant,
            &ViewFilters::default(),
            &sql_view_plan,
            "SELECT id FROM v_pts",
            &[],
            LibraryPeekConfig {
                limit: 100,
                config_max_rows: 100_000,
                max_source_rows_per_vd: 1_000_000,
                entry: Instant::now(),
                effective_wait_secs: 5,
                max_resources: 0,
                first_page_size: 2,
            },
            &materialized,
        )
        .await
        .expect("max_resources=0 oneshot peek ok");
        assert_eq!(zero_cap.receipt.stop, StopReason::Scan);
        assert_eq!(zero_cap.receipt.basis, PeekBasis::Prefix);
        assert!(!zero_cap.receipt.complete);
        assert_eq!(zero_cap.receipt.rows, 0);
        assert_eq!(zero_cap.receipt.resources, 0);

        // R11: Empty-type leaf fails closed with SqlQueryError::Internal.
        let empty_type_plan = GraphPlan {
            nodes: vec![PlanNode::Leaf {
                internal_name: "__sof_node_0".to_string(),
                view: simple_leaf_view("", "empty_type"),
            }],
            dependencies: Vec::new(),
            subject_edges: vec![Edge {
                label: "pts".to_string(),
                target_internal_name: "__sof_node_0".to_string(),
            }],
        };
        let err = run_library_prefix_peek(
            &runner,
            &tenant,
            &ViewFilters::default(),
            &empty_type_plan,
            "SELECT id FROM pts",
            &[],
            LibraryPeekConfig {
                limit: 100,
                config_max_rows: 100_000,
                max_source_rows_per_vd: 1_000_000,
                entry: Instant::now(),
                effective_wait_secs: 5,
                max_resources: 10,
                first_page_size: 2,
            },
            &materialized,
        )
        .await
        .err()
        .expect("empty-type leaf must fail closed");
        assert!(matches!(err, SqlQueryError::Internal(_)), "{err:?}");
    }

    /// R10: Raw body `_limit` extraction and validation reject negative, zero,
    /// and > 1000 values (including `4294967297` on 64-bit) before narrowing.
    #[test]
    fn raw_peek_limit_validation_rejects_out_of_range_before_narrowing() {
        use serde_json::json;

        assert_eq!(validate_peek_limit_raw(None).unwrap(), 100);
        assert_eq!(validate_peek_limit_raw(Some(1)).unwrap(), 1);
        assert_eq!(validate_peek_limit_raw(Some(1000)).unwrap(), 1000);
        for bad in [-1_i128, 0, 1001, 4_294_967_297] {
            assert!(
                matches!(
                    validate_peek_limit_raw(Some(bad)),
                    Err(RestError::BadRequest { .. })
                ),
                "expected 400 for _limit={bad}"
            );
        }

        for bad_json in [
            json!({"resourceType": "Parameters", "parameter": [{"name": "_limit", "valueInteger": -1}]}),
            json!({"resourceType": "Parameters", "parameter": [{"name": "_limit", "valueInteger": 0}]}),
            json!({"resourceType": "Parameters", "parameter": [{"name": "_limit", "valueInteger": 1001}]}),
            json!({"resourceType": "Parameters", "parameter": [{"name": "_limit", "valueInteger": 4_294_967_297_i64}]}),
        ] {
            let res = extract_raw_body_limit(&bad_json).and_then(validate_peek_limit_raw);
            assert!(
                matches!(res, Err(RestError::BadRequest { .. })),
                "expected 400 for body {bad_json}"
            );
        }
    }

    #[test]
    fn compute_cohort_receipt_matrix() {
        let base = CohortReceiptInput {
            patients: 5,
            caller_picked: false,
            cohort_truncated: false,
            any_leaf_capped: false,
            has_prefix_non_compartment: false,
            stop: StopReason::End,
            monotone: true,
            volatile: false,
            uses_resolve: false,
            embedded_sql_view: false,
            multi_relation: true,
            rows: 12,
            resources: 17,
            elapsed_ms: 42,
            effective_wait_secs: 5,
        };

        // 1. Server-picked monotone cohort join -> subset, complete=?0, no joins key, patients=5.
        let r1 = PeekReceipt::compute_cohort(base);
        assert!(!r1.complete);
        assert_eq!(r1.basis, PeekBasis::Cohort);
        assert_eq!(r1.fidelity, PeekFidelity::Subset);
        assert_eq!(r1.joins, None);
        assert_eq!(r1.patients, Some(5));
        assert_eq!(r1.applied_mode, AppliedPeekMode::Cohort);
        assert_eq!(r1.preference_applied_value(), "peek=cohort, wait=5");
        assert_eq!(
            r1.to_rfc8941(),
            "complete=?0, stop=end, basis=cohort, fidelity=subset, patients=5, rows=12, resources=17, elapsed-ms=42"
        );

        // 2. Caller-picked untruncated uncapped pure cohort with stop=end -> complete=?1, fidelity=exact (B14).
        let r2 = PeekReceipt::compute_cohort(CohortReceiptInput {
            caller_picked: true,
            ..base
        });
        assert!(r2.complete);
        assert_eq!(r2.fidelity, PeekFidelity::Exact);
        assert_eq!(r2.joins, None);

        // 3. Caller-picked truncated cohort -> complete=?0.
        let r3 = PeekReceipt::compute_cohort(CohortReceiptInput {
            caller_picked: true,
            cohort_truncated: true,
            stop: StopReason::Scan,
            ..base
        });
        assert!(!r3.complete);
        assert_eq!(r3.stop, StopReason::Scan);

        // 4. Capped leaf on multi-relation join -> fidelity=estimate, joins=unaligned, complete=?0.
        let r4 = PeekReceipt::compute_cohort(CohortReceiptInput {
            caller_picked: true,
            any_leaf_capped: true,
            stop: StopReason::Scan,
            ..base
        });
        assert!(!r4.complete);
        assert_eq!(r4.fidelity, PeekFidelity::Estimate);
        assert_eq!(r4.joins, Some(PeekJoins::Unaligned));
        assert!(r4.to_rfc8941().contains("joins=unaligned, patients=5"));

        // 5. Prefix-sliced non-compartment leaf on multi-relation join -> joins=unaligned.
        let r5 = PeekReceipt::compute_cohort(CohortReceiptInput {
            has_prefix_non_compartment: true,
            ..base
        });
        assert_eq!(r5.joins, Some(PeekJoins::Unaligned));

        // 6. Volatile or resolve() or non-monotone (partial) -> fidelity=estimate, complete=?0.
        for inp in [
            CohortReceiptInput {
                caller_picked: true,
                volatile: true,
                ..base
            },
            CohortReceiptInput {
                caller_picked: true,
                uses_resolve: true,
                ..base
            },
            CohortReceiptInput {
                caller_picked: false,
                monotone: false,
                ..base
            },
            CohortReceiptInput {
                caller_picked: false,
                embedded_sql_view: true,
                ..base
            },
        ] {
            let r = PeekReceipt::compute_cohort(inp);
            assert_eq!(r.fidelity, PeekFidelity::Estimate);
            assert!(!r.complete);
        }

        // 7. Caller-picked non-monotone aggregate (untruncated, uncapped, stop=end) -> complete=?1, fidelity=exact (B14).
        let r7 = PeekReceipt::compute_cohort(CohortReceiptInput {
            caller_picked: true,
            monotone: false,
            multi_relation: false,
            ..base
        });
        assert!(r7.complete);
        assert_eq!(r7.fidelity, PeekFidelity::Exact);
    }

    /// B14: Exhaustive check that no receipt builder (`compute`,
    /// `compute_library`, `compute_cohort`) can ever produce `complete=?1`
    /// with a fidelity other than `exact`.
    #[test]
    fn receipt_invariant_complete_implies_exact_across_all_bases() {
        let stops = [
            StopReason::End,
            StopReason::Rows,
            StopReason::Scan,
            StopReason::Time,
        ];
        for end_reached in [false, true] {
            for stop in stops {
                let r = PeekReceipt::compute(end_reached, stop, 10, 20, 5, 5);
                if r.complete {
                    assert_eq!(
                        r.fidelity,
                        PeekFidelity::Exact,
                        "compute violated invariant: {r:?}"
                    );
                }
                let r_res = r.with_resolve_caveat();
                assert!(!r_res.complete);
            }
        }
        for all_leaves_whole in [false, true] {
            for stop in stops {
                for monotone in [false, true] {
                    for volatile in [false, true] {
                        for uses_resolve in [false, true] {
                            for embedded_sql_view in [false, true] {
                                for multi_relation in [false, true] {
                                    let r = PeekReceipt::compute_library(LibraryReceiptInput {
                                        all_leaves_whole,
                                        stop,
                                        monotone,
                                        volatile,
                                        uses_resolve,
                                        embedded_sql_view,
                                        multi_relation,
                                        applied_mode: AppliedPeekMode::Prefix,
                                        rows: 10,
                                        resources: 20,
                                        elapsed_ms: 5,
                                        effective_wait_secs: 5,
                                    });
                                    if r.complete {
                                        assert_eq!(
                                            r.fidelity,
                                            PeekFidelity::Exact,
                                            "compute_library violated invariant: {r:?}"
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        for caller_picked in [false, true] {
            for cohort_truncated in [false, true] {
                for any_leaf_capped in [false, true] {
                    for has_prefix_non_compartment in [false, true] {
                        for stop in stops {
                            for monotone in [false, true] {
                                for volatile in [false, true] {
                                    for uses_resolve in [false, true] {
                                        for embedded_sql_view in [false, true] {
                                            for multi_relation in [false, true] {
                                                let r = PeekReceipt::compute_cohort(
                                                    CohortReceiptInput {
                                                        patients: 3,
                                                        caller_picked,
                                                        cohort_truncated,
                                                        any_leaf_capped,
                                                        has_prefix_non_compartment,
                                                        stop,
                                                        monotone,
                                                        volatile,
                                                        uses_resolve,
                                                        embedded_sql_view,
                                                        multi_relation,
                                                        rows: 10,
                                                        resources: 20,
                                                        elapsed_ms: 5,
                                                        effective_wait_secs: 5,
                                                    },
                                                );
                                                if r.complete {
                                                    assert_eq!(
                                                        r.fidelity,
                                                        PeekFidelity::Exact,
                                                        "compute_cohort violated invariant: {r:?}"
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// B8: When `cohort_resource_ids` returns `Ok(None)` for a Patient-compartment
    /// leaf (`Observation`), `prepare_cohort_slices` fails closed with
    /// `SqlQueryError::Internal` instead of falling back to `Ids([])` or prefix.
    #[tokio::test]
    async fn cohort_compartment_leaf_returning_none_fails_closed() {
        use helios_persistence::core::sof_runner::RowStream;
        use helios_persistence::tenant::{TenantId, TenantPermissions};

        struct NoneForObsRunner;
        #[async_trait::async_trait]
        impl SofRunner for NoneForObsRunner {
            fn runner_name(&self) -> &'static str {
                "none-for-obs-mock"
            }
            fn supports_slices(&self) -> bool {
                true
            }
            fn supports_cohort(&self) -> bool {
                true
            }
            async fn cohort_resource_ids(
                &self,
                _tenant: &TenantContext,
                _fhir_version: FhirVersion,
                resource_type: &str,
                source: CohortSource<'_>,
                _cap: usize,
            ) -> Result<Option<(Vec<String>, bool)>, SofError> {
                match (resource_type, source) {
                    ("Patient", CohortSource::FirstK { .. }) => {
                        Ok(Some((vec!["p-1".to_string()], false)))
                    }
                    ("Observation", _) => Ok(None),
                    _ => Ok(Some((Vec::new(), false))),
                }
            }
            async fn run_view(
                &self,
                _tenant: &TenantContext,
                _view_definition: Value,
                _filters: ViewFilters,
            ) -> Result<RowStream, SofError> {
                Ok(Box::pin(futures::stream::empty()))
            }
        }

        let runner: Arc<dyn SofRunner> = Arc::new(NoneForObsRunner);
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let leaves = vec![LeafDescriptor {
            internal_name: "__sof_node_0".to_string(),
            resource_type: "Observation".to_string(),
            max_slice_page: None,
        }];
        let config = LibraryPeekConfig {
            limit: 10,
            config_max_rows: 100,
            max_source_rows_per_vd: 1000,
            entry: Instant::now(),
            effective_wait_secs: 5,
            max_resources: 100,
            first_page_size: 16,
        };
        let cohort = LibraryCohortConfig {
            fhir_version: FhirVersion::R4,
            patients_k: 5,
            max_patients: 50,
        };
        let err = match prepare_cohort_slices(
            &runner,
            &tenant,
            &ViewFilters::default(),
            &leaves,
            config,
            cohort,
            Instant::now() + Duration::from_secs(5),
        )
        .await
        {
            Err(e) => e,
            Ok(_) => panic!("Ok(None) on compartment leaf must fail closed with Internal"),
        };
        assert!(
            matches!(err, SqlQueryError::Internal(_)),
            "expected SqlQueryError::Internal, got {err:?}"
        );
    }

    /// C4: When `FirstK` stops early on budget (returning fewer than
    /// `patients_k` IDs with `capped = true`), `prepare_cohort_slices` shrinks
    /// `patients=K'`, marks `any_leaf_capped = true` (`stop=scan`), and passes
    /// the exact same reduced cohort to the `Patient` leaf and every
    /// compartment leaf.
    #[tokio::test]
    async fn prepare_cohort_slices_budget_capped_first_k_shares_reduced_cohort_across_leaves() {
        use helios_persistence::core::sof_runner::RowStream;
        use helios_persistence::tenant::{TenantId, TenantPermissions};
        use std::sync::Mutex;

        struct BudgetCappedFirstKRunner {
            obs_patients_seen: Arc<Mutex<Vec<Vec<String>>>>,
        }
        #[async_trait::async_trait]
        impl SofRunner for BudgetCappedFirstKRunner {
            fn runner_name(&self) -> &'static str {
                "budget-capped-first-k-mock"
            }
            fn supports_slices(&self) -> bool {
                true
            }
            fn supports_cohort(&self) -> bool {
                true
            }
            async fn cohort_resource_ids(
                &self,
                _tenant: &TenantContext,
                _fhir_version: FhirVersion,
                resource_type: &str,
                source: CohortSource<'_>,
                _cap: usize,
            ) -> Result<Option<(Vec<String>, bool)>, SofError> {
                match (resource_type, source) {
                    ("Patient", CohortSource::FirstK { .. }) => {
                        // Requested 5, budget stopped early at 2 with capped=true.
                        Ok(Some((vec!["p-1".to_string(), "p-2".to_string()], true)))
                    }
                    ("Observation", CohortSource::Patients(pats)) => {
                        self.obs_patients_seen.lock().unwrap().push(pats.to_vec());
                        Ok(Some((vec!["o-1".to_string(), "o-2".to_string()], false)))
                    }
                    _ => Ok(Some((Vec::new(), false))),
                }
            }
            async fn run_view(
                &self,
                _tenant: &TenantContext,
                _view_definition: Value,
                _filters: ViewFilters,
            ) -> Result<RowStream, SofError> {
                Ok(Box::pin(futures::stream::empty()))
            }
        }

        let obs_seen = Arc::new(Mutex::new(Vec::new()));
        let runner: Arc<dyn SofRunner> = Arc::new(BudgetCappedFirstKRunner {
            obs_patients_seen: Arc::clone(&obs_seen),
        });
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let leaves = vec![
            LeafDescriptor {
                internal_name: "__sof_node_0".to_string(),
                resource_type: "Patient".to_string(),
                max_slice_page: None,
            },
            LeafDescriptor {
                internal_name: "__sof_node_1".to_string(),
                resource_type: "Observation".to_string(),
                max_slice_page: None,
            },
        ];
        let config = LibraryPeekConfig {
            limit: 10,
            config_max_rows: 100,
            max_source_rows_per_vd: 1000,
            entry: Instant::now(),
            effective_wait_secs: 5,
            max_resources: 100,
            first_page_size: 16,
        };
        let cohort = LibraryCohortConfig {
            fhir_version: FhirVersion::R4,
            patients_k: 5,
            max_patients: 50,
        };

        let CohortPrep::Ready(prep) = prepare_cohort_slices(
            &runner,
            &tenant,
            &ViewFilters::default(),
            &leaves,
            config,
            cohort,
            Instant::now() + Duration::from_secs(5),
        )
        .await
        .expect("prepare_cohort_slices") else {
            panic!("expected CohortPrep::Ready");
        };

        assert_eq!(
            prep.patients, 2,
            "patients=K' must reflect the shrunk cohort"
        );
        assert!(
            prep.any_leaf_capped,
            "budget-capped FirstK must set any_leaf_capped"
        );

        let expected_cohort = vec!["p-1".to_string(), "p-2".to_string()];
        assert_eq!(
            prep.slices.get("__sof_node_0"),
            Some(&ViewSlice::Ids(Arc::from(expected_cohort.clone()))),
            "Patient leaf must receive the exact reduced cohort"
        );
        let seen = obs_seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0], expected_cohort,
            "compartment leaf must query the exact same reduced cohort as Patient leaf"
        );

        let receipt = PeekReceipt::compute_cohort(CohortReceiptInput {
            patients: prep.patients,
            caller_picked: prep.caller_picked,
            cohort_truncated: prep.cohort_truncated,
            any_leaf_capped: prep.any_leaf_capped,
            has_prefix_non_compartment: prep.has_prefix_non_compartment,
            stop: StopReason::Scan,
            monotone: true,
            volatile: false,
            uses_resolve: false,
            embedded_sql_view: false,
            multi_relation: true,
            rows: 2,
            resources: prep.resources,
            elapsed_ms: 5,
            effective_wait_secs: 5,
        });
        assert_eq!(receipt.stop, StopReason::Scan);
        assert_eq!(receipt.patients, Some(2));
        assert!(!receipt.complete);
    }
}

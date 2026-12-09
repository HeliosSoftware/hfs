//! Helios FHIR Server Persistence Layer
//!
//! This crate provides a polyglot persistence layer for storing and retrieving FHIR resources.
//! It supports multiple database backends via feature flags and provides configurable
//! multitenancy with full FHIR search capabilities.
//!
//! # Features
//!
//! - **Multiple Backends**: SQLite, PostgreSQL, MongoDB, Elasticsearch, S3
//! - **Multitenancy**: Shared-schema isolation via a `tenant_id` discriminator on
//!   every backend; the S3 backend additionally offers a bucket-per-tenant mode
//! - **Full FHIR Search**: All parameter types, modifiers, chaining, _include/_revinclude
//! - **Versioning**: Full resource history with optimistic locking
//! - **Transactions**: ACID transactions with bundle support
//!
//! # Backend Features
//!
//! Enable backends with feature flags in `Cargo.toml`:
//!
//! ```toml
//! [dependencies]
//! helios-persistence = { version = "0.1", features = ["postgres", "R4"] }
//! ```
//!
//! Available backend features:
//! - `sqlite` (default) - SQLite with in-memory and file modes
//! - `postgres` - PostgreSQL with JSONB storage
//! - `mongodb` - MongoDB document storage
//! - `elasticsearch` - Elasticsearch for full-text search
//! - `s3` - AWS S3 object storage
//!
//! The `cassandra` and `neo4j` features are placeholders: they pull in driver
//! dependencies but no backend is implemented behind them. See [`backends`] for
//! details.
//!
//! FHIR version features:
//! - `R4`, `R4B`, `R5`, `R6`
//!
//! # Architecture
//!
//! The persistence layer is organized into several modules:
//!
//! - [`tenant`] - Multi-tenant support with mandatory tenant context
//! - [`types`] - Core types for stored resources and search
//! - [`error`] - Error types for all operations
//! - [`core`] - Storage traits and abstractions
//! - [`backends`] - Backend implementations (SQLite, PostgreSQL, etc.)
//!
//! # Tenant Isolation
//!
//! There is one isolation model: **shared schema with a `tenant_id`
//! discriminator**, chosen deliberately in design discussion
//! [#28](https://github.com/HeliosSoftware/hfs/discussions/28), which surveyed
//! schema-per-tenant and database-per-tenant and selected shared-schema as the
//! pragmatic choice for SQL-backed FHIR persistence.
//!
//! Every tenant-scoped operation on [`core::ResourceStorage`] takes a
//! [`tenant::TenantContext`] as its first argument, so such an operation cannot
//! be *constructed* without tenant scope. This is a guarantee about call sites,
//! not about the SQL each backend emits: the `tenant_id` predicate itself is
//! hand-written per query, and a handful of methods are intentionally
//! cross-tenant (e.g. the admin aggregate `count_by_tenant`, the tenant
//! registry calls) and take no context by design. The control on the emitted
//! predicate is review, not the type system; a database-enforced layer
//! (PostgreSQL RLS) is tracked in
//! [#381](https://github.com/HeliosSoftware/hfs/issues/381).
//!
//! Each backend applies the discriminator in its own idiom: a `tenant_id`
//! column and leading-column composite indexes (SQLite, PostgreSQL), a
//! `tenant_id` field (MongoDB), a per-tenant index plus a `tenant_id` term
//! filter (Elasticsearch), and a tenant-scoped key prefix (S3).
//!
//! The S3 backend additionally supports a per-tenant *physical* boundary — a
//! dedicated bucket, with its own IAM/policy surface — via
//! `S3TenancyMode::BucketPerTenant` (a tenant absent from the bucket map is
//! refused with `TenantError::UnmappedTenant`; only the `__system__` tenant
//! falls back, to the optional `default_system_bucket`, which also holds the
//! cross-tenant control-plane state). Schema-per-tenant and database-per-tenant
//! are **not** offered for the SQL backends; unwired SQL generators for them
//! were removed in
//! [#370](https://github.com/HeliosSoftware/hfs/issues/370).
//!
//! # Quick Start
//!
//! ```no_run
//! use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
//! use helios_persistence::types::StoredResource;
//! use helios_fhir::FhirVersion;
//! use serde_json::json;
//!
//! // Create a tenant context (required for all operations)
//! let tenant = TenantContext::new(
//!     TenantId::new("my-organization"),
//!     TenantPermissions::full_access(),
//! );
//!
//! // Create a stored resource
//! let resource = StoredResource::new(
//!     "Patient",
//!     "patient-123",
//!     tenant.tenant_id().clone(),
//!     json!({
//!         "resourceType": "Patient",
//!         "id": "patient-123",
//!         "name": [{"family": "Smith", "given": ["John"]}]
//!     }),
//!     FhirVersion::default(),
//! );
//!
//! // The resource includes persistence metadata
//! assert_eq!(resource.version_id(), "1");
//! assert_eq!(resource.url(), "Patient/patient-123");
//! ```
//!
//! # Multitenancy
//!
//! All storage operations require a [`TenantContext`](tenant::TenantContext), ensuring
//! tenant isolation at the type level. There is no way to bypass this requirement.
//!
//! ```
//! use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions, Operation};
//!
//! // Full access tenant
//! let admin_ctx = TenantContext::new(
//!     TenantId::new("acme"),
//!     TenantPermissions::full_access(),
//! );
//!
//! // Read-only tenant
//! let reader_ctx = TenantContext::new(
//!     TenantId::new("acme"),
//!     TenantPermissions::read_only(),
//! );
//!
//! // Check permissions
//! assert!(admin_ctx.check_permission(Operation::Create, "Patient").is_ok());
//! assert!(reader_ctx.check_permission(Operation::Create, "Patient").is_err());
//! ```
//!
//! # Search
//!
//! Build search queries with full FHIR search support:
//!
//! ```
//! use helios_persistence::types::{
//!     SearchQuery, SearchParameter, SearchParamType, SearchValue,
//!     SearchModifier, SortDirective, IncludeDirective, IncludeType,
//! };
//!
//! // Simple search
//! let query = SearchQuery::new("Patient")
//!     .with_parameter(SearchParameter {
//!         name: "name".to_string(),
//!         param_type: SearchParamType::String,
//!         modifier: Some(SearchModifier::Contains),
//!         values: vec![SearchValue::eq("smith")],
//!         chain: vec![],
//!         components: vec![],
//!     })
//!     .with_sort(SortDirective::parse("-_lastUpdated"))
//!     .with_count(20);
//!
//! // With _include
//! let query_with_include = SearchQuery::new("Observation")
//!     .with_include(IncludeDirective {
//!         include_type: IncludeType::Include,
//!         source_type: "Observation".to_string(),
//!         search_param: "patient".to_string(),
//!         target_type: Some("Patient".to_string()),
//!         iterate: false,
//!     });
//! ```

#![warn(missing_docs)]
#![warn(rustdoc::missing_crate_level_docs)]
// The Elasticsearch index mapping is built with a single large `json!` literal;
// the added `_contained` fields push it past the default macro recursion limit.
#![recursion_limit = "256"]

pub mod advisor;
pub mod backends;
pub mod composite;
/// Process-exit removal of the shared testcontainers the lib tests park in
/// `static`s. Declared once here so every backend's tests share one exit hook.
#[cfg(all(test, any(feature = "postgres", feature = "mongodb")))]
#[path = "../tests/common/container_cleanup.rs"]
pub(crate) mod container_cleanup;
pub mod core;
pub mod error;
pub mod perf;
pub mod search;
pub mod sof;
pub mod tenant;
#[cfg(test)]
pub(crate) mod test_audit;
pub mod types;

/// Default FHIR version for backend configuration fields.
///
/// Used as the `#[serde(default = "...")]` source for `fhir_version` fields on the
/// backend `Config` structs. Unlike `#[serde(default)]` — which would require the
/// `Default` impl for `FhirVersion` that is gated on `feature = "R4"` — this
/// resolves to [`helios_fhir::FhirVersion::default_enabled`], which is available in
/// any single-version-minimal build (e.g. R4B-only).
///
/// Only the backends whose `Config` carries a `fhir_version` field reference it
/// (SQLite/Postgres/MongoDB/Elasticsearch); the S3 config does not.
#[cfg(any(
    feature = "sqlite",
    feature = "postgres",
    feature = "mongodb",
    feature = "elasticsearch"
))]
pub(crate) fn default_fhir_version() -> helios_fhir::FhirVersion {
    helios_fhir::FhirVersion::default_enabled()
}

// The address rule for requests to caller-chosen destinations, for crates that
// reach it through this one.
pub use helios_observability::egress;

// Re-export commonly used types at crate root
pub use error::{StorageError, StorageResult};
pub use tenant::{TenantContext, TenantId, TenantPermissions};
pub use types::{Pagination, SearchQuery, StoredResource};

// Re-export core traits
pub use core::{
    Backend, BackendKind, CapabilityProvider, ResourceStorage, SearchProvider, Transaction,
    TransactionProvider, VersionedStorage,
};

// NOTE: `IsolationLevel` is deliberately NOT re-exported here. This path used to
// resolve to the removed tenancy enum (`Logical | Schema | Physical`), which
// shadowed the live transaction enum of the same name at
// [`core::IsolationLevel`] (`ReadCommitted | RepeatableRead | Serializable |
// Snapshot`). Re-exporting the transaction one under the vacated path would keep
// the name alive while silently changing its meaning for any downstream user —
// the worst kind of break, because it compiles. Reach it at its own path.

/// Crate version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Crate name.
pub const NAME: &str = env!("CARGO_PKG_NAME");

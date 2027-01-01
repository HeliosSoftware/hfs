//! FHIR Search Parameter Management and Extraction.
//!
//! This module provides comprehensive search support including:
//!
//! - [`registry`] - In-memory registry of active SearchParameters
//! - [`loader`] - Loads parameters from embedded, stored, and config sources
//! - [`extractor`] - FHIRPath-based value extraction from resources
//! - [`converters`] - Conversion between FHIRPath results and index values
//! - [`composite_value`] - Splitting composite search values and the arity gate
//! - [`date_value`] - The shared grammar, precision range and prefix mapping for date search values
//! - [`writer`] - Trait for writing extracted values to search indexes
//! - [`reindex`] - $reindex operation for rebuilding search indexes
//! - [`errors`] - Search-specific error types
//!
//! # Search Parameter Lifecycle
//!
//! ```text
//! 1. POST /SearchParameter (status: active)
//!    └── Registry updated
//!    └── New resources indexed with this parameter
//!    └── Existing resources NOT indexed (require $reindex)
//!
//! 2. $reindex operation
//!    └── Indexes existing resources for new/changed SearchParameters
//!    └── Can target specific resource types or all
//!
//! 3. PUT /SearchParameter (status: retired)
//!    └── Parameter no longer usable in searches
//!    └── Index entries remain (can be cleaned up later)
//!
//! 4. DELETE /SearchParameter
//!    └── Parameter removed from registry
//!    └── Index entries deleted
//! ```
//!
//! # Three Sources of SearchParameter Definitions
//!
//! 1. **Embedded Standard Parameters**: Built-in R4/R5/R6 standard search
//!    parameters (bundled at compile time)
//! 2. **Stored SearchParameter Resources**: Custom parameters POSTed to
//!    the server (persisted in database)
//! 3. **Runtime Configuration**: Optional config file for server-specific
//!    customizations
//!
//! # Example
//!
//! ```ignore
//! use helios_persistence::search::{
//!     SearchParameterRegistry, SearchParameterLoader, SearchParameterExtractor,
//! };
//!
//! // Load and register parameters
//! let loader = SearchParameterLoader::new(FhirVersion::R4);
//! let mut registry = SearchParameterRegistry::new();
//! registry.load_all(&loader).await?;
//!
//! // Extract searchable values from a resource
//! let extractor = SearchParameterExtractor::new(Arc::new(registry), FhirVersion::R4);
//! let values = extractor.extract(&patient_json, "Patient")?;
//!
//! for value in values {
//!     println!("{}: {:?}", value.param_name, value.value);
//! }
//! ```

pub mod chain_resolver;
pub mod composite_value;
pub mod conditional;
pub mod converters;
pub mod date_value;
pub mod errors;
pub mod extractor;
pub mod implied_system;
pub mod in_resolver;
pub mod list_resolver;
pub mod loader;
pub mod metadata_modifier;
pub mod numeric_value;
pub mod range;
pub mod registry;
pub mod reindex;
pub mod reindex_checkpoint;
/// Shared by the writers that extract on a rayon pool; without either of
/// them it is dead code, which the single-backend clippy matrix refuses.
#[cfg(any(feature = "elasticsearch", feature = "mongodb"))]
pub(crate) mod reindex_prepare;
/// Only the SQLite, PostgreSQL and MongoDB sources split a type into id
/// ranges; an S3-only build would otherwise carry it as dead code.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mongodb"))]
pub(crate) mod reindex_split;
mod reindex_stats;
pub mod seeder;
pub mod tenant_registries;
pub mod text_fold;
pub mod type_qualifier;
pub mod uri;
pub mod value_parser;
pub mod writer;

// Re-export main types
pub use chain_resolver::{
    ChainHopGuard, ChainResolveOptions, TerminologyExpander, TerminologyExpansion, chain_hop_types,
    query_has_chains, resolve_chains, resolve_chains_with,
};
pub use composite_value::validate_composite_values;
pub use conditional::{
    build_conditional_parameters, build_conditional_query, build_conditional_query_from_pairs,
    parse_conditional_criteria,
};
pub use converters::{
    DateEnd, IMPLICIT_TOKEN_SYSTEM, IndexValue, QuantityHigh, ValueConverter,
    implicit_system_candidates,
};
pub use date_value::{
    ApproxMargin, DatePredicate, DateValueError, DateValueErrorReason, DateValuePrecision,
    FhirDateValue, OPEN_START, RangeCondition, RangePredicate, StorageResolution, indexed_end,
    indexed_range, open_end, open_start, parse_stored_date, validate_date_parameter,
    validate_date_values,
};
pub use errors::{ExtractionError, LoaderError, RegistryError, ReindexError};
pub use extractor::{
    ContainedExtraction, ExtractedValue, ExtractionFailure, SearchParameterExtractor,
};
pub use implied_system::{
    NO_TOKEN_SYSTEM, implied_code_system, narrow_implied_code_systems,
    narrow_parameter_implied_code_systems,
};
pub use in_resolver::{query_has_in, resolve_in, resolve_in_with};
pub use list_resolver::{MembershipGuard, query_has_list, resolve_list, resolve_list_with};
pub use loader::SearchParameterLoader;
pub use metadata_modifier::reject_unsupported_metadata_modifier;
pub use numeric_value::{
    FhirNumberValue, FhirQuantityValue, NumberValueError, NumberValueErrorReason,
    validate_numeric_parameter, validate_numeric_values,
};
pub use range::{
    Cmp, QUANTITY_OPEN_HIGH, QUANTITY_OPEN_LOW, QuantityBound, QuantityIntervalPredicate,
    approx_range, canonical_range, implicit_precision, implicit_range,
    mapped_quantity_interval_predicate, quantity_interval_predicate,
};
pub use registry::{
    RegistryUpdate, SearchParameterDefinition, SearchParameterRegistry, SearchParameterSource,
    SearchParameterStatus, fallback_param_type, resolve_param_targets, resolve_param_type,
};
pub use reindex::{
    DEFERRED_REINDEX_BATCH_SIZE, DeferredReindexLedger, MAX_AUTO_REINDEX_STREAMS, ReindexCoverage,
    ReindexIdRange, ReindexOnFinish, ReindexOperation, ReindexPageStats, ReindexProgress,
    ReindexProgressError, ReindexRequest, ReindexSource, ReindexStatus, ReindexTarget,
    ReindexableStorage, ResourcePage, ResourceRef, SkippedResource, auto_reindex_streams,
};
pub use reindex_checkpoint::{
    CheckpointProgress, CheckpointScope, CheckpointWalk, IndexState, ReindexCheckpoint,
    StreamCheckpoint,
};
pub use seeder::{
    SeedOutcome, seed_spec_compartment_definitions, seed_spec_search_parameters,
    seed_tenant_conformance,
};
pub use tenant_registries::{StoredParamLoader, TenantSearchRegistries};
pub use text_fold::fold_text;
pub use type_qualifier::ResourceTypeScope;
pub use uri::{
    MAX_ABOVE_VALUE_BYTES, MAX_PARENT_URIS, compute_parent_uris, validate_uri_above_values,
};
pub use value_parser::{
    EMPTY_VALUE_REASON, has_empty_value, modifier_requires_terminology, param_requires_terminology,
    parse_typed_values, split_unescaped_commas, validate_modifier, validate_value_presence,
};
pub use writer::SearchIndexWriter;

/// Returns the `resource_type` scope entries that must be marked dirty in
/// `search_index_dirty` when a `SearchParameter` resource is created, updated,
/// deleted, restored, or purged.
///
/// Any `SearchParameter` targeting `Resource`, `DomainResource`, an empty/missing
/// `base` array, or non-string `base` entries marks `"*"` (tenant-wide);
/// otherwise each distinct concrete `base` type is returned.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) fn search_parameter_dirty_types(resource: &serde_json::Value) -> Vec<String> {
    let Some(bases) = resource.get("base").and_then(serde_json::Value::as_array) else {
        return vec!["*".to_string()];
    };
    if bases.is_empty() {
        return vec!["*".to_string()];
    }
    let mut out = Vec::with_capacity(bases.len());
    for entry in bases {
        let Some(base) = entry.as_str() else {
            return vec!["*".to_string()];
        };
        if base.is_empty() || base == "Resource" || base == "DomainResource" {
            return vec!["*".to_string()];
        }
        if !out.iter().any(|existing: &String| existing == base) {
            out.push(base.to_string());
        }
    }
    if out.is_empty() {
        vec!["*".to_string()]
    } else {
        out
    }
}

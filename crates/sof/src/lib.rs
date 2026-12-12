//! # SQL-on-FHIR Implementation
//!
//! This crate provides a complete implementation of the [SQL-on-FHIR
//! specification](http://hl7.org/fhir/uv/sql-on-fhir),
//! enabling the transformation of FHIR resources into tabular data using declarative
//! ViewDefinitions. It supports all major FHIR versions (R4, R4B, R5, R6) through
//! a version-agnostic abstraction layer.

//!
//! There are three consumers of this crate:
//! - [sof_cli](../sof_cli/index.html) - A command-line interface for the SQL-on-FHIR implementation,
//!   allowing users to execute ViewDefinition transformations on FHIR Bundle resources
//!   and output the results in various formats.
//! - [sof_server](../sof_server/index.html) - A stateless HTTP server implementation for the SQL-on-FHIR specification,
//!   enabling HTTP-based access to ViewDefinition transformation capabilities.
//! - [hfs](../hfs/index.html) - The full featured Helios FHIR Server.
//!
//! ## Architecture
//!
//! The SOF crate is organized around these key components:
//! - **Version-agnostic enums** ([`SofViewDefinition`], [`SofBundle`]): Multi-version containers
//! - **Processing engine** ([`run_view_definition`]): Core transformation logic
//! - **Output formats** ([`ContentType`]): Support for CSV, JSON, NDJSON, and Parquet
//! - **Trait abstractions** ([`ViewDefinitionTrait`], [`BundleTrait`]): Version independence
//!
//! ## Key Features
//!
//! - **Multi-version FHIR support**: Works with R4, R4B, R5, and R6 resources
//! - **FHIRPath evaluation**: Complex path expressions for data extraction
//! - **forEach iteration**: Supports flattening of nested FHIR structures
//! - **unionAll operations**: Combines multiple select statements
//! - **Collection handling**: Proper array serialization for multi-valued fields
//! - **Output formats**: CSV (with/without headers), JSON, NDJSON, Parquet support
//!
//! ## Usage Example
//!
//! ```rust
//! # #[cfg(not(target_os = "windows"))]
//! # {
//! use helios_sof::{SofViewDefinition, SofBundle, ContentType, run_view_definition};
//! use helios_fhir::FhirVersion;
//!
//! # #[cfg(feature = "R4")]
//! # {
//! // Parse a ViewDefinition and Bundle from JSON
//! let view_definition_json = r#"{
//!     "resourceType": "ViewDefinition",
//!     "status": "active",
//!     "resource": "Patient",
//!     "select": [{
//!         "column": [{
//!             "name": "id",
//!             "path": "id"
//!         }, {
//!             "name": "name",
//!             "path": "name.family"
//!         }]
//!     }]
//! }"#;
//!
//! let bundle_json = r#"{
//!     "resourceType": "Bundle",
//!     "type": "collection",
//!     "entry": [{
//!         "resource": {
//!             "resourceType": "Patient",
//!             "id": "example",
//!             "name": [{
//!                 "family": "Doe",
//!                 "given": ["John"]
//!             }]
//!         }
//!     }]
//! }"#;
//!
//! let view_definition: helios_fhir::r4::ViewDefinition = serde_json::from_str(view_definition_json)?;
//! let bundle: helios_fhir::r4::Bundle = serde_json::from_str(bundle_json)?;
//!
//! // Wrap in version-agnostic containers
//! let sof_view = SofViewDefinition::R4(view_definition);
//! let sof_bundle = SofBundle::R4(bundle);
//!
//! // Transform to CSV with headers
//! let csv_output = run_view_definition(
//!     sof_view,
//!     sof_bundle,
//!     ContentType::CsvWithHeader
//! )?;
//!
//! // Check the CSV output
//! let csv_string = String::from_utf8(csv_output)?;
//! assert!(csv_string.contains("id,name"));
//! // CSV values are quoted
//! assert!(csv_string.contains("example") && csv_string.contains("Doe"));
//! # }
//! # }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! ## Advanced Features
//!
//! ### forEach Iteration
//!
//! ViewDefinitions can iterate over collections using `forEach` and `forEachOrNull`:
//!
//! ```json
//! {
//!   "select": [{
//!     "forEach": "name",
//!     "column": [{
//!       "name": "family_name",
//!       "path": "family"
//!     }]
//!   }]
//! }
//! ```
//!
//! ### Constants and Variables
//!
//! Define reusable values in ViewDefinitions:
//!
//! ```json
//! {
//!   "constant": [{
//!     "name": "system",
//!     "valueString": "http://loinc.org"
//!   }],
//!   "select": [{
//!     "where": [{
//!       "path": "code.coding.system = %system"
//!     }]
//!   }]
//! }
//! ```
//!
//! ### Where Clauses
//!
//! Filter resources using FHIRPath expressions:
//!
//! ```json
//! {
//!   "where": [{
//!     "path": "active = true"
//!   }, {
//!     "path": "birthDate.exists()"
//!   }]
//! }
//! ```
//!
//! ## Error Handling
//!
//! The crate provides comprehensive error handling through [`SofError`]:
//!
//! ```rust,no_run
//! use helios_sof::{SofError, SofViewDefinition, SofBundle, ContentType, run_view_definition};
//!
//! # let view = SofViewDefinition::R4(helios_fhir::r4::ViewDefinition::default());
//! # let bundle = SofBundle::R4(helios_fhir::r4::Bundle::default());
//! # let content_type = ContentType::Json;
//! match run_view_definition(view, bundle, content_type) {
//!     Ok(output) => {
//!         // Process successful transformation
//!     },
//!     Err(SofError::InvalidViewDefinition(msg)) => {
//!         eprintln!("ViewDefinition validation failed: {}", msg);
//!     },
//!     Err(SofError::FhirPathError(msg)) => {
//!         eprintln!("FHIRPath evaluation failed: {}", msg);
//!     },
//!     Err(e) => {
//!         eprintln!("Other error: {}", e);
//!     }
//! }
//! ```
//! ## Feature Flags
//!
//! Enable support for specific FHIR versions:
//! - `R4`: FHIR 4.0.1 support
//! - `R4B`: FHIR 4.3.0 support
//! - `R5`: FHIR 5.0.0 support
//! - `R6`: FHIR 6.0.0 support

pub mod app;
pub mod canonical;
pub mod column_types;
pub mod columnar;
pub mod columnar_stream;
pub mod compartment;
pub mod constants;
pub mod data_source;
mod error;
pub mod fhir_format;
mod handlers;
/// Structural + FHIRPath-syntax linting for ViewDefinition documents (#753)
/// - see [`lint::lint_view_definition`].
pub mod lint;
mod models;
pub mod params;
pub mod parquet_schema;
mod parquet_zip;
pub mod reference_collector;
pub mod remote_fetch;
pub mod remote_resolver;
mod response_body;
pub mod run_limits;
pub mod sqlquery;
pub mod traits;

pub use column_types::{
    ANSI_TYPE_TAG, AnsiType, ColumnTypeInfo, default_for_fhir_type, default_for_fhirpath_type,
    resolve_columns,
};
pub use compartment::{resolve_group_members_to_patient_refs, resource_in_patient_compartment};
pub use constants::{ConstantValue, parse_constant_from_json};
pub use params::{
    ExtractedRunParams, ReferenceParameterError, body_has_subject, extract_run_params_checked,
    extract_run_params_from_json, split_csv_refs,
};
pub use remote_fetch::{RemoteResolver, prefetch_external_resources};
pub use remote_resolver::{
    AllowedBaseUrl, DenyReason, FetchDecision, RemoteResolveConfig, is_blocked_address,
    is_disallowed_ip, parse_allowed_base_urls,
};
pub use run_limits::{
    MAX_REPEAT_NODES_PER_RUN, MAX_ROW_COMBINATIONS_PER_RESOURCE, RunLimits, run_blocking,
    with_run_limits,
};
pub use sqlquery::{
    BINDABLE_PARAMETER_TYPES, BoundParam, ColumnFhirType, DependsOnView, InMemorySqlEngine,
    LibraryParameter, NativeDialect, Placeholder, QueryResult, ScanError, ScanResult,
    SourcePosition, SqlQueryError, SqlQueryLibrary, SqlQueryRunParams, TableRef, TableSchema,
    bind_supplied_params, extract_sqlquery_params_from_json, format_fhir_parameters,
    parse_sqlquery_library, parse_sqlquery_library_for, scan_sql, undeclared_tables,
};

use chrono::{DateTime, Utc};
use helios_fhirpath::{
    EvaluationContext, EvaluationResult, TerminologySession, UnresolvedIdentifierPolicy,
    evaluate_expression, evaluate_expression_typed,
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use thiserror::Error;
use traits::*;

// Re-export commonly used types and traits for easier access
/// Arrow and Parquet as built against by this crate, so dependents that
/// handle record batches need no matching dependency of their own.
pub use arrow;
pub use helios_fhir::FhirVersion;
pub use parquet;
pub use traits::{BundleTrait, ResourceTrait, ViewDefinitionTrait};

/// Multi-version ViewDefinition container supporting version-agnostic operations.
///
/// This enum provides a unified interface for working with ViewDefinition resources
/// across different FHIR specification versions. It enables applications to handle
/// multiple FHIR versions simultaneously while maintaining type safety.
///
/// # Supported Versions
///
/// - **R4**: FHIR 4.0.1 ViewDefinition (normative)
/// - **R4B**: FHIR 4.3.0 ViewDefinition (ballot)
/// - **R5**: FHIR 5.0.0 ViewDefinition (ballot)
/// - **R6**: FHIR 6.0.0 ViewDefinition (draft)
///
/// # Examples
///
/// ```rust
/// use helios_sof::{SofViewDefinition, ContentType};
/// # #[cfg(feature = "R4")]
/// use helios_fhir::r4::ViewDefinition;
///
/// # #[cfg(feature = "R4")]
/// # {
/// // Parse from JSON
/// let json = r#"{
///     "resourceType": "ViewDefinition",
///     "resource": "Patient",
///     "select": [{
///         "column": [{
///             "name": "id",
///             "path": "id"
///         }]
///     }]
/// }"#;
///
/// let view_def: ViewDefinition = serde_json::from_str(json)?;
/// let sof_view = SofViewDefinition::R4(view_def);
///
/// // Check version
/// assert_eq!(sof_view.version(), helios_fhir::FhirVersion::R4);
/// # }
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone)]
pub enum SofViewDefinition {
    #[cfg(feature = "R4")]
    R4(helios_fhir::r4::ViewDefinition),
    #[cfg(feature = "R4B")]
    R4B(helios_fhir::r4b::ViewDefinition),
    #[cfg(feature = "R5")]
    R5(helios_fhir::r5::ViewDefinition),
    #[cfg(feature = "R6")]
    R6(helios_fhir::r6::ViewDefinition),
}

impl SofViewDefinition {
    /// The columns declared by this ViewDefinition (name, optional FHIR `type`,
    /// `collection`), used to fix the Parquet / Arrow schema before any row is
    /// seen. Empty if the definition cannot be serialised.
    pub fn declared_columns(&self) -> Vec<sqlquery::engine::DeclaredColumn> {
        self.to_json()
            .map(|v| sqlquery::engine::declared_columns(&v))
            .unwrap_or_default()
    }

    /// Like [`Self::declared_columns`], but each column also carries its
    /// resolved SQL type (default mapping or `ansi/type` tag), and an unknown,
    /// non-string or incompatible `ansi/type` tag is an error naming the
    /// column ([`SofError::InvalidViewDefinition`]) instead of being ignored.
    pub fn try_declared_columns(&self) -> Result<Vec<sqlquery::engine::DeclaredColumn>, SofError> {
        let json = self.to_json().map_err(|e| {
            SofError::InvalidViewDefinition(format!(
                "failed to serialize ViewDefinition to resolve column types: {e}"
            ))
        })?;
        sqlquery::engine::try_declared_columns(&json)
    }

    fn to_json(&self) -> Result<serde_json::Value, serde_json::Error> {
        match self {
            #[cfg(feature = "R4")]
            SofViewDefinition::R4(vd) => serde_json::to_value(vd),
            #[cfg(feature = "R4B")]
            SofViewDefinition::R4B(vd) => serde_json::to_value(vd),
            #[cfg(feature = "R5")]
            SofViewDefinition::R5(vd) => serde_json::to_value(vd),
            #[cfg(feature = "R6")]
            SofViewDefinition::R6(vd) => serde_json::to_value(vd),
        }
    }

    /// Returns the FHIR specification version of this ViewDefinition.
    ///
    /// This method provides version detection for multi-version applications,
    /// enabling version-specific processing logic and compatibility checks.
    ///
    /// # Returns
    ///
    /// The `FhirVersion` enum variant corresponding to this ViewDefinition's specification.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use helios_sof::SofViewDefinition;
    /// use helios_fhir::FhirVersion;
    ///
    /// # #[cfg(feature = "R5")]
    /// # {
    /// # let view_def = helios_fhir::r5::ViewDefinition::default();
    /// let sof_view = SofViewDefinition::R5(view_def);
    /// assert_eq!(sof_view.version(), helios_fhir::FhirVersion::R5);
    /// # }
    /// ```
    pub fn version(&self) -> helios_fhir::FhirVersion {
        match self {
            #[cfg(feature = "R4")]
            SofViewDefinition::R4(_) => helios_fhir::FhirVersion::R4,
            #[cfg(feature = "R4B")]
            SofViewDefinition::R4B(_) => helios_fhir::FhirVersion::R4B,
            #[cfg(feature = "R5")]
            SofViewDefinition::R5(_) => helios_fhir::FhirVersion::R5,
            #[cfg(feature = "R6")]
            SofViewDefinition::R6(_) => helios_fhir::FhirVersion::R6,
        }
    }
}

/// Multi-version Bundle container supporting version-agnostic operations.
///
/// This enum provides a unified interface for working with FHIR Bundle resources
/// across different FHIR specification versions. Bundles contain the actual FHIR
/// resources that will be processed by ViewDefinitions.
///
/// # Supported Versions
///
/// - **R4**: FHIR 4.0.1 Bundle (normative)
/// - **R4B**: FHIR 4.3.0 Bundle (ballot)
/// - **R5**: FHIR 5.0.0 Bundle (ballot)
/// - **R6**: FHIR 6.0.0 Bundle (draft)
///
/// # Examples
///
/// ```rust
/// # #[cfg(not(target_os = "windows"))]
/// # {
/// use helios_sof::SofBundle;
/// # #[cfg(feature = "R4")]
/// use helios_fhir::r4::Bundle;
///
/// # #[cfg(feature = "R4")]
/// # {
/// // Parse from JSON
/// let json = r#"{
///     "resourceType": "Bundle",
///     "type": "collection",
///     "entry": [{
///         "resource": {
///             "resourceType": "Patient",
///             "id": "example"
///         }
///     }]
/// }"#;
///
/// let bundle: Bundle = serde_json::from_str(json)?;
/// let sof_bundle = SofBundle::R4(bundle);
///
/// // Check version compatibility
/// assert_eq!(sof_bundle.version(), helios_fhir::FhirVersion::R4);
/// # }
/// # }
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone)]
pub enum SofBundle {
    #[cfg(feature = "R4")]
    R4(helios_fhir::r4::Bundle),
    #[cfg(feature = "R4B")]
    R4B(helios_fhir::r4b::Bundle),
    #[cfg(feature = "R5")]
    R5(helios_fhir::r5::Bundle),
    #[cfg(feature = "R6")]
    R6(helios_fhir::r6::Bundle),
}

impl SofBundle {
    /// Returns the FHIR specification version of this Bundle.
    ///
    /// This method provides version detection for multi-version applications,
    /// ensuring that ViewDefinitions and Bundles use compatible FHIR versions.
    ///
    /// # Returns
    ///
    /// The `FhirVersion` enum variant corresponding to this Bundle's specification.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use helios_sof::SofBundle;
    /// use helios_fhir::FhirVersion;
    ///
    /// # #[cfg(feature = "R4")]
    /// # {
    /// # let bundle = helios_fhir::r4::Bundle::default();
    /// let sof_bundle = SofBundle::R4(bundle);
    /// assert_eq!(sof_bundle.version(), helios_fhir::FhirVersion::R4);
    /// # }
    /// ```
    pub fn version(&self) -> helios_fhir::FhirVersion {
        match self {
            #[cfg(feature = "R4")]
            SofBundle::R4(_) => helios_fhir::FhirVersion::R4,
            #[cfg(feature = "R4B")]
            SofBundle::R4B(_) => helios_fhir::FhirVersion::R4B,
            #[cfg(feature = "R5")]
            SofBundle::R5(_) => helios_fhir::FhirVersion::R5,
            #[cfg(feature = "R6")]
            SofBundle::R6(_) => helios_fhir::FhirVersion::R6,
        }
    }
}

/// Multi-version CapabilityStatement container supporting version-agnostic operations.
///
/// This enum provides a unified interface for working with CapabilityStatement resources
/// across different FHIR specification versions. It enables applications to handle
/// multiple FHIR versions simultaneously while maintaining type safety.
///
/// # Supported Versions
///
/// - **R4**: FHIR 4.0.1 CapabilityStatement (normative)
/// - **R4B**: FHIR 4.3.0 CapabilityStatement (ballot)
/// - **R5**: FHIR 5.0.0 CapabilityStatement (ballot)
/// - **R6**: FHIR 6.0.0 CapabilityStatement (draft)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SofCapabilityStatement {
    #[cfg(feature = "R4")]
    R4(helios_fhir::r4::CapabilityStatement),
    #[cfg(feature = "R4B")]
    R4B(helios_fhir::r4b::CapabilityStatement),
    #[cfg(feature = "R5")]
    R5(helios_fhir::r5::CapabilityStatement),
    #[cfg(feature = "R6")]
    R6(helios_fhir::r6::CapabilityStatement),
}

impl SofCapabilityStatement {
    /// Returns the FHIR specification version of this CapabilityStatement.
    pub fn version(&self) -> helios_fhir::FhirVersion {
        match self {
            #[cfg(feature = "R4")]
            SofCapabilityStatement::R4(_) => helios_fhir::FhirVersion::R4,
            #[cfg(feature = "R4B")]
            SofCapabilityStatement::R4B(_) => helios_fhir::FhirVersion::R4B,
            #[cfg(feature = "R5")]
            SofCapabilityStatement::R5(_) => helios_fhir::FhirVersion::R5,
            #[cfg(feature = "R6")]
            SofCapabilityStatement::R6(_) => helios_fhir::FhirVersion::R6,
        }
    }
}

/// Type alias for the version-independent Parameters container.
///
/// This alias provides backward compatibility while using the unified
/// VersionIndependentParameters from the helios_fhir crate.
pub type SofParameters = helios_fhir::VersionIndependentParameters;

/// Comprehensive error type for SQL-on-FHIR operations.
///
/// This enum covers all possible error conditions that can occur during
/// ViewDefinition processing, from validation failures to output formatting issues.
/// Each variant provides specific context about the error to aid in debugging.
///
/// # Error Categories
///
/// - **Validation**: ViewDefinition structure and logic validation
/// - **Evaluation**: FHIRPath expression evaluation failures
/// - **I/O**: File and serialization operations
/// - **Format**: Output format conversion issues
///
/// # Examples
///
/// ```rust,no_run
/// use helios_sof::{SofError, SofViewDefinition, SofBundle, ContentType, run_view_definition};
///
/// # let view = SofViewDefinition::R4(helios_fhir::r4::ViewDefinition::default());
/// # let bundle = SofBundle::R4(helios_fhir::r4::Bundle::default());
/// # let content_type = ContentType::Json;
/// match run_view_definition(view, bundle, content_type) {
///     Ok(output) => {
///         println!("Transformation successful");
///     },
///     Err(SofError::InvalidViewDefinition(msg)) => {
///         eprintln!("ViewDefinition validation failed: {}", msg);
///     },
///     Err(SofError::FhirPathError(msg)) => {
///         eprintln!("FHIRPath evaluation error: {}", msg);
///     },
///     Err(SofError::UnsupportedContentType(format)) => {
///         eprintln!("Unsupported output format: {}", format);
///     },
///     Err(e) => {
///         eprintln!("Other error: {}", e);
///     }
/// }
/// ```
#[derive(Debug, Error)]
pub enum SofError {
    /// ViewDefinition structure or logic validation failed.
    ///
    /// This error occurs when a ViewDefinition contains invalid or inconsistent
    /// configuration, such as missing required fields, invalid FHIRPath expressions,
    /// or incompatible select/unionAll structures.
    #[error("Invalid ViewDefinition: {0}")]
    InvalidViewDefinition(String),

    /// FHIRPath expression evaluation failed.
    ///
    /// This error occurs when a FHIRPath expression in a ViewDefinition cannot
    /// be evaluated, either due to syntax errors or runtime evaluation issues.
    #[error("FHIRPath evaluation error: {0}")]
    FhirPathError(String),

    /// JSON serialization/deserialization failed.
    ///
    /// This error occurs when parsing input JSON or serializing output data fails,
    /// typically due to malformed JSON or incompatible data structures.
    #[error("Serialization error: {0}")]
    SerializationError(#[from] serde_json::Error),

    /// CSV processing failed.
    ///
    /// This error occurs during CSV output generation, such as when writing
    /// headers or data rows to the CSV format.
    #[error("CSV error: {0}")]
    CsvError(#[from] csv::Error),

    /// File I/O operation failed.
    ///
    /// This error occurs when reading input files or writing output files fails,
    /// typically due to permission issues or missing files.
    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),

    /// Unsupported output content type requested.
    ///
    /// This error occurs when an invalid or unimplemented content type is
    /// specified for output formatting.
    #[error("Unsupported content type: {0}")]
    UnsupportedContentType(String),

    /// CSV writer internal error.
    ///
    /// This error occurs when the CSV writer encounters an internal issue
    /// that prevents successful output generation.
    #[error("CSV writer error: {0}")]
    CsvWriterError(String),

    /// Arrow conversion or IPC serialization error.
    ///
    /// This error occurs when building Arrow record batches or writing the
    /// Arrow IPC stream fails.
    #[error("Arrow conversion error: {0}")]
    ArrowConversionError(String),

    /// Invalid source parameter value.
    ///
    /// This error occurs when the source parameter contains an invalid URL or path.
    #[error("Invalid source: {0}")]
    InvalidSource(String),

    /// Source not found.
    ///
    /// This error occurs when the specified source file or URL cannot be found.
    #[error("Source not found: {0}")]
    SourceNotFound(String),

    /// Failed to fetch data from source.
    ///
    /// This error occurs when fetching data from a remote source fails.
    #[error("Failed to fetch source: {0}")]
    SourceFetchError(String),

    /// Failed to read source data.
    ///
    /// This error occurs when reading data from the source fails.
    #[error("Failed to read source: {0}")]
    SourceReadError(String),

    /// Invalid content in source.
    ///
    /// This error occurs when the source content is not valid FHIR data.
    #[error("Invalid source content: {0}")]
    InvalidSourceContent(String),

    /// Unsupported source protocol.
    ///
    /// This error occurs when the source URL uses an unsupported protocol.
    #[error("Unsupported source protocol: {0}")]
    UnsupportedSourceProtocol(String),

    /// Parquet conversion error.
    ///
    /// This error occurs when converting data to Parquet format fails.
    #[error("Parquet conversion error: {0}")]
    ParquetConversionError(String),

    /// A `patient` / `group` reference supplied to `$viewdefinition-run` does
    /// not resolve against the supplied resources. Per the SoF v2 spec, this
    /// is a `400 Bad Request` (mapped to OperationOutcome `not-found` /
    /// `invalid`), not a silent empty-result.
    #[error("Referenced resource not found: {0}")]
    ReferencedResourceNotFound(String),

    /// The run was cancelled through its [`RunLimits`] before it finished,
    /// because the caller that was waiting for it went away.
    #[error("View execution was cancelled")]
    Cancelled,
}

/// Supported output content types for ViewDefinition transformations.
///
/// This enum defines the available output formats for transformed FHIR data.
/// Each format has specific characteristics and use cases for different
/// integration scenarios.
///
/// # Format Descriptions
///
/// - **CSV**: Comma-separated values without headers
/// - **CSV with Headers**: Comma-separated values with column headers
/// - **JSON**: Pretty-printed JSON array of objects
/// - **NDJSON**: Newline-delimited JSON (one object per line)
/// - **Parquet**: Apache Parquet columnar format (planned)
///
/// # Examples
///
/// ```rust
/// use helios_sof::ContentType;
///
/// // Parse from string
/// let csv_type = ContentType::from_string("text/csv")?;
/// assert_eq!(csv_type, ContentType::CsvWithHeader);  // Default includes headers
///
/// let json_type = ContentType::from_string("application/json")?;
/// assert_eq!(json_type, ContentType::Json);
///
/// // CSV without headers
/// let csv_no_headers = ContentType::from_string("text/csv;header=false")?;
/// assert_eq!(csv_no_headers, ContentType::Csv);
/// # Ok::<(), helios_sof::SofError>(())
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentType {
    /// Comma-separated values format without headers
    Csv,
    /// Comma-separated values format with column headers
    CsvWithHeader,
    /// Pretty-printed JSON array format
    Json,
    /// Newline-delimited JSON format (NDJSON)
    NdJson,
    /// Apache Parquet columnar format (not yet implemented)
    Parquet,
    /// Apache Arrow IPC stream format — the same record batches the Parquet
    /// path builds, encoded for zero-parse consumption of live query results
    ArrowIpc,
}

impl ContentType {
    /// Parse a content type from its MIME type string representation.
    ///
    /// This method converts standard MIME type strings to the corresponding
    /// ContentType enum variants. It supports the SQL-on-FHIR specification's
    /// recommended content types.
    ///
    /// # Supported MIME Types
    ///
    /// - `"text/csv"` → [`ContentType::Csv`]
    /// - `"text/csv"` → [`ContentType::CsvWithHeader`] (default: headers included)
    /// - `"text/csv;header=true"` → [`ContentType::CsvWithHeader`]
    /// - `"text/csv;header=false"` → [`ContentType::Csv`]
    /// - `"application/json"` → [`ContentType::Json`]
    /// - `"application/ndjson"` → [`ContentType::NdJson`]
    /// - `"application/x-ndjson"` → [`ContentType::NdJson`]
    /// - `"application/vnd.apache.parquet"` → [`ContentType::Parquet`] (spec native media type)
    /// - `"application/octet-stream"` → [`ContentType::Parquet`] (spec Accept-table value)
    /// - `"application/parquet"` → [`ContentType::Parquet`] (permissive alias)
    ///
    /// # Arguments
    ///
    /// * `s` - The MIME type string to parse
    ///
    /// # Returns
    ///
    /// * `Ok(ContentType)` - Successfully parsed content type
    /// * `Err(SofError::UnsupportedContentType)` - Unknown or unsupported MIME type
    ///
    /// # Examples
    ///
    /// ```rust
    /// use helios_sof::ContentType;
    ///
    /// // Shortened format names
    /// let csv = ContentType::from_string("csv")?;
    /// assert_eq!(csv, ContentType::CsvWithHeader);
    ///
    /// let json = ContentType::from_string("json")?;
    /// assert_eq!(json, ContentType::Json);
    ///
    /// let ndjson = ContentType::from_string("ndjson")?;
    /// assert_eq!(ndjson, ContentType::NdJson);
    ///
    /// // Full MIME types still supported
    /// let csv_mime = ContentType::from_string("text/csv")?;
    /// assert_eq!(csv_mime, ContentType::CsvWithHeader);
    ///
    /// // CSV with headers explicitly
    /// let csv_headers = ContentType::from_string("text/csv;header=true")?;
    /// assert_eq!(csv_headers, ContentType::CsvWithHeader);
    ///
    /// // CSV without headers
    /// let csv_no_headers = ContentType::from_string("text/csv;header=false")?;
    /// assert_eq!(csv_no_headers, ContentType::Csv);
    ///
    /// // JSON format
    /// let json_mime = ContentType::from_string("application/json")?;
    /// assert_eq!(json_mime, ContentType::Json);
    ///
    /// // Error for unsupported type
    /// assert!(ContentType::from_string("text/plain").is_err());
    /// # Ok::<(), helios_sof::SofError>(())
    /// ```
    pub fn from_string(s: &str) -> Result<Self, SofError> {
        match s {
            // Shortened format names
            "csv" => Ok(ContentType::CsvWithHeader),
            "json" => Ok(ContentType::Json),
            "ndjson" => Ok(ContentType::NdJson),
            "parquet" => Ok(ContentType::Parquet),
            "arrow" => Ok(ContentType::ArrowIpc),
            // Full MIME types (for Accept header compatibility)
            "text/csv;header=false" => Ok(ContentType::Csv),
            "text/csv" | "text/csv;header=true" => Ok(ContentType::CsvWithHeader),
            "application/json" => Ok(ContentType::Json),
            "application/ndjson" | "application/x-ndjson" => Ok(ContentType::NdJson),
            // `application/vnd.apache.parquet` is the format's native media
            // type per the spec's Common Operation Behavior table;
            // `application/octet-stream` is the spec Accept-table value
            // (audit item #8) and `application/parquet` is kept as a
            // permissive alias for backwards-compat with clients that
            // still send it.
            "application/vnd.apache.parquet"
            | "application/octet-stream"
            | "application/parquet" => Ok(ContentType::Parquet),
            "application/vnd.apache.arrow.stream" => Ok(ContentType::ArrowIpc),
            _ => Err(SofError::UnsupportedContentType(s.to_string())),
        }
    }

    /// The format's native media type per the SoF v2 spec's Common Operation
    /// Behavior output-format table. This is the `Content-Type` served for
    /// the raw-payload (default) representation.
    pub fn mime_type(&self) -> &'static str {
        match self {
            ContentType::Csv | ContentType::CsvWithHeader => "text/csv",
            ContentType::Json => "application/json",
            ContentType::NdJson => "application/x-ndjson",
            ContentType::Parquet => "application/vnd.apache.parquet",
            ContentType::ArrowIpc => "application/vnd.apache.arrow.stream",
        }
    }
}

/// Returns the FHIR version string for the newest enabled version.
///
/// This function provides the version string that should be used in CapabilityStatements
/// and other FHIR resources that need to specify their version.
pub fn get_fhir_version_string() -> &'static str {
    let newest_version = get_newest_enabled_fhir_version();

    match newest_version {
        #[cfg(feature = "R4")]
        helios_fhir::FhirVersion::R4 => "4.0.1",
        #[cfg(feature = "R4B")]
        helios_fhir::FhirVersion::R4B => "4.3.0",
        #[cfg(feature = "R5")]
        helios_fhir::FhirVersion::R5 => "5.0.0",
        #[cfg(feature = "R6")]
        helios_fhir::FhirVersion::R6 => "6.0.0",
        // A `FhirVersion` variant can exist without helios-sof enabling the
        // matching feature: another crate in the build graph (e.g. helios-audit,
        // whose R5/R6 features alias to helios-fhir/R4B for the BALP baseline)
        // can turn on a helios-fhir version feature that helios-sof did not.
        // `newest_version` always comes from helios-sof's own features, so this
        // arm is genuinely unreachable at runtime.
        #[allow(unreachable_patterns)]
        _ => unreachable!(
            "get_newest_enabled_fhir_version only returns versions enabled for helios-sof"
        ),
    }
}

/// Returns the newest FHIR version that is enabled at compile time.
///
/// This function uses compile-time feature detection to determine which FHIR
/// version should be used when multiple versions are enabled. The priority order
/// is: R6 > R5 > R4B > R4, where newer versions take precedence.
///
/// # Examples
///
/// ```rust
/// use helios_sof::{get_newest_enabled_fhir_version, FhirVersion};
///
/// # #[cfg(any(feature = "R4", feature = "R4B", feature = "R5", feature = "R6"))]
/// # {
/// let version = get_newest_enabled_fhir_version();
/// // If R5 and R4 are both enabled, this returns R5
/// # }
/// ```
///
/// # Panics
///
/// This function will panic at compile time if no FHIR version features are enabled.
pub fn get_newest_enabled_fhir_version() -> helios_fhir::FhirVersion {
    #[cfg(feature = "R6")]
    return helios_fhir::FhirVersion::R6;

    #[cfg(all(feature = "R5", not(feature = "R6")))]
    return helios_fhir::FhirVersion::R5;

    #[cfg(all(feature = "R4B", not(feature = "R5"), not(feature = "R6")))]
    return helios_fhir::FhirVersion::R4B;

    #[cfg(all(
        feature = "R4",
        not(feature = "R4B"),
        not(feature = "R5"),
        not(feature = "R6")
    ))]
    return helios_fhir::FhirVersion::R4;

    #[cfg(not(any(feature = "R4", feature = "R4B", feature = "R5", feature = "R6")))]
    panic!("At least one FHIR version feature must be enabled");
}

/// A single row of processed tabular data from ViewDefinition transformation.
///
/// This struct represents one row in the output table, containing values for
/// each column defined in the ViewDefinition. Values are stored as optional
/// JSON values to handle nullable fields and diverse FHIR data types.
///
/// # Structure
///
/// Each `ProcessedRow` contains a vector of optional JSON values, where:
/// - `Some(value)` represents a non-null column value
/// - `None` represents a null/missing column value
/// - The order matches the column order in [`ProcessedResult::columns`]
///
/// # Examples
///
/// ```rust
/// use helios_sof::ProcessedRow;
/// use serde_json::Value;
///
/// let row = ProcessedRow {
///     values: vec![
///         Some(Value::String("patient-123".to_string())),
///         Some(Value::String("Doe".to_string())),
///         None, // Missing birth date
///         Some(Value::Bool(true)),
///     ]
/// };
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessedRow {
    /// Column values for this row, ordered according to ProcessedResult::columns
    pub values: Vec<Option<serde_json::Value>>,
}

/// Complete result of ViewDefinition transformation containing columns and data rows.
///
/// This struct represents the tabular output from processing a ViewDefinition
/// against a Bundle of FHIR resources. It contains both the column definitions
/// and the actual data rows in a format ready for serialization to various
/// output formats.
///
/// # Structure
///
/// - [`columns`](Self::columns): Ordered list of column names from the ViewDefinition
/// - [`rows`](Self::rows): Data rows where each row contains values in column order
///
/// # Examples
///
/// ```rust
/// use helios_sof::{ProcessedResult, ProcessedRow};
/// use serde_json::Value;
///
/// let result = ProcessedResult {
///     columns: vec![
///         "patient_id".to_string(),
///         "family_name".to_string(),
///         "given_name".to_string(),
///     ],
///     rows: vec![
///         ProcessedRow {
///             values: vec![
///                 Some(Value::String("patient-1".to_string())),
///                 Some(Value::String("Smith".to_string())),
///                 Some(Value::String("John".to_string())),
///             ]
///         },
///         ProcessedRow {
///             values: vec![
///                 Some(Value::String("patient-2".to_string())),
///                 Some(Value::String("Doe".to_string())),
///                 None, // Missing given name
///             ]
///         },
///     ]
/// };
///
/// assert_eq!(result.columns.len(), 3);
/// assert_eq!(result.rows.len(), 2);
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessedResult {
    /// Ordered list of column names as defined in the ViewDefinition
    pub columns: Vec<String>,
    /// Data rows containing values for each column
    pub rows: Vec<ProcessedRow>,
}

/// Execute a SQL-on-FHIR ViewDefinition transformation on a FHIR Bundle.
///
/// This is the main entry point for SQL-on-FHIR transformations. It processes
/// a ViewDefinition against a Bundle of FHIR resources and produces output in
/// the specified format. The function handles version compatibility, validation,
/// FHIRPath evaluation, and output formatting.
///
/// # Arguments
///
/// * `view_definition` - The ViewDefinition containing transformation logic
/// * `bundle` - The Bundle containing FHIR resources to process
/// * `content_type` - The desired output format
///
/// # Returns
///
/// * `Ok(Vec<u8>)` - Formatted output bytes ready for writing to file or stdout
/// * `Err(SofError)` - Detailed error information about what went wrong
///
/// # Validation
///
/// The function performs comprehensive validation:
/// - FHIR version compatibility between ViewDefinition and Bundle
/// - ViewDefinition structure and logic validation
/// - FHIRPath expression syntax and evaluation
/// - Output format compatibility
///
/// # Examples
///
/// ```rust
/// use helios_sof::{SofViewDefinition, SofBundle, ContentType, run_view_definition};
///
/// # #[cfg(feature = "R4")]
/// # {
/// // Create a simple ViewDefinition
/// let view_json = serde_json::json!({
///     "resourceType": "ViewDefinition",
///     "status": "active",
///     "resource": "Patient",
///     "select": [{
///         "column": [{
///             "name": "id",
///             "path": "id"
///         }]
///     }]
/// });
/// let view_def: helios_fhir::r4::ViewDefinition = serde_json::from_value(view_json)?;
///
/// // Create a simple Bundle
/// let bundle_json = serde_json::json!({
///     "resourceType": "Bundle",
///     "type": "collection",
///     "entry": []
/// });
/// let bundle: helios_fhir::r4::Bundle = serde_json::from_value(bundle_json)?;
///
/// let sof_view = SofViewDefinition::R4(view_def);
/// let sof_bundle = SofBundle::R4(bundle);
///
/// // Generate CSV with headers
/// let csv_output = run_view_definition(
///     sof_view,
///     sof_bundle,
///     ContentType::CsvWithHeader
/// )?;
///
/// // Write to file or stdout
/// std::fs::write("output.csv", csv_output)?;
/// # }
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// # Error Handling
///
/// Common error scenarios:
///
/// ```rust,no_run
/// use helios_sof::{SofError, SofViewDefinition, SofBundle, ContentType, run_view_definition};
///
/// # let view = SofViewDefinition::R4(helios_fhir::r4::ViewDefinition::default());
/// # let bundle = SofBundle::R4(helios_fhir::r4::Bundle::default());
/// # let content_type = ContentType::Json;
/// match run_view_definition(view, bundle, content_type) {
///     Ok(output) => {
///         println!("Success: {} bytes generated", output.len());
///     },
///     Err(SofError::InvalidViewDefinition(msg)) => {
///         eprintln!("ViewDefinition error: {}", msg);
///     },
///     Err(SofError::FhirPathError(msg)) => {
///         eprintln!("FHIRPath error: {}", msg);
///     },
///     Err(e) => {
///         eprintln!("Other error: {}", e);
///     }
/// }
/// ```
pub fn run_view_definition(
    view_definition: SofViewDefinition,
    bundle: SofBundle,
    content_type: ContentType,
) -> Result<Vec<u8>, SofError> {
    run_view_definition_with_options(view_definition, bundle, content_type, RunOptions::default())
}

/// Parses a JSON value into a [`SofViewDefinition`] using the newest enabled
/// FHIR version.
///
/// Use [`parse_view_definition_for_version`] to pick a specific version (for
/// example when matching the FHIR version of an inline `Bundle` parameter).
pub fn parse_view_definition(json: serde_json::Value) -> Result<SofViewDefinition, SofError> {
    parse_view_definition_for_version(json, get_newest_enabled_fhir_version())
}

/// Parses a JSON value into a [`SofViewDefinition`] using the specified FHIR
/// version.
pub fn parse_view_definition_for_version(
    json: serde_json::Value,
    version: helios_fhir::FhirVersion,
) -> Result<SofViewDefinition, SofError> {
    // Validate column tags on the raw JSON first: the typed deserializer
    // rejects e.g. a non-string tag `value` with a generic serde message that
    // does not name the column.
    if json.is_object() {
        column_types::resolve_columns(&json)?;
    }
    match version {
        #[cfg(feature = "R4")]
        helios_fhir::FhirVersion::R4 => {
            let view_def: helios_fhir::r4::ViewDefinition =
                serde_json::from_value(json).map_err(|e| {
                    SofError::InvalidViewDefinition(format!("Invalid R4 ViewDefinition: {}", e))
                })?;
            Ok(SofViewDefinition::R4(view_def))
        }
        #[cfg(feature = "R4B")]
        helios_fhir::FhirVersion::R4B => {
            let view_def: helios_fhir::r4b::ViewDefinition =
                serde_json::from_value(json).map_err(|e| {
                    SofError::InvalidViewDefinition(format!("Invalid R4B ViewDefinition: {}", e))
                })?;
            Ok(SofViewDefinition::R4B(view_def))
        }
        #[cfg(feature = "R5")]
        helios_fhir::FhirVersion::R5 => {
            let view_def: helios_fhir::r5::ViewDefinition =
                serde_json::from_value(json).map_err(|e| {
                    SofError::InvalidViewDefinition(format!("Invalid R5 ViewDefinition: {}", e))
                })?;
            Ok(SofViewDefinition::R5(view_def))
        }
        #[cfg(feature = "R6")]
        helios_fhir::FhirVersion::R6 => {
            let view_def: helios_fhir::r6::ViewDefinition =
                serde_json::from_value(json).map_err(|e| {
                    SofError::InvalidViewDefinition(format!("Invalid R6 ViewDefinition: {}", e))
                })?;
            Ok(SofViewDefinition::R6(view_def))
        }
        // The requested `FhirVersion` variant may exist (because another crate
        // enabled a helios-fhir version feature) while helios-sof was not built
        // with support for it. Report that rather than failing to compile.
        #[allow(unreachable_patterns)]
        _ => Err(SofError::InvalidViewDefinition(format!(
            "helios-sof was not compiled with support for FHIR version {:?}",
            version
        ))),
    }
}

/// Wraps a list of raw FHIR resources in a `collection` Bundle of the newest
/// enabled FHIR version.
pub fn create_bundle_from_resources(
    resources: Vec<serde_json::Value>,
) -> Result<SofBundle, SofError> {
    create_bundle_from_resources_for_version(resources, get_newest_enabled_fhir_version())
}

/// Wraps a list of raw FHIR resources in a `collection` Bundle of the
/// specified FHIR version.
pub fn create_bundle_from_resources_for_version(
    resources: Vec<serde_json::Value>,
    version: helios_fhir::FhirVersion,
) -> Result<SofBundle, SofError> {
    let bundle_json = serde_json::json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": resources.into_iter().map(|resource| {
            serde_json::json!({ "resource": resource })
        }).collect::<Vec<_>>()
    });

    match version {
        #[cfg(feature = "R4")]
        helios_fhir::FhirVersion::R4 => {
            let bundle: helios_fhir::r4::Bundle =
                serde_json::from_value(bundle_json).map_err(|e| {
                    SofError::InvalidViewDefinition(format!("Failed to create R4 Bundle: {}", e))
                })?;
            Ok(SofBundle::R4(bundle))
        }
        #[cfg(feature = "R4B")]
        helios_fhir::FhirVersion::R4B => {
            let bundle: helios_fhir::r4b::Bundle =
                serde_json::from_value(bundle_json).map_err(|e| {
                    SofError::InvalidViewDefinition(format!("Failed to create R4B Bundle: {}", e))
                })?;
            Ok(SofBundle::R4B(bundle))
        }
        #[cfg(feature = "R5")]
        helios_fhir::FhirVersion::R5 => {
            let bundle: helios_fhir::r5::Bundle =
                serde_json::from_value(bundle_json).map_err(|e| {
                    SofError::InvalidViewDefinition(format!("Failed to create R5 Bundle: {}", e))
                })?;
            Ok(SofBundle::R5(bundle))
        }
        #[cfg(feature = "R6")]
        helios_fhir::FhirVersion::R6 => {
            let bundle: helios_fhir::r6::Bundle =
                serde_json::from_value(bundle_json).map_err(|e| {
                    SofError::InvalidViewDefinition(format!("Failed to create R6 Bundle: {}", e))
                })?;
            Ok(SofBundle::R6(bundle))
        }
        // See the note in `parse_view_definition_for_version`: the variant can
        // exist without helios-sof having the matching feature enabled.
        #[allow(unreachable_patterns)]
        _ => Err(SofError::InvalidViewDefinition(format!(
            "helios-sof was not compiled with support for FHIR version {:?}",
            version
        ))),
    }
}

/// Precomputed compartment filter built from patient and group references.
///
/// Separates the one-time setup (absent-target validation, group member
/// resolution, patient-set construction) from the per-resource membership
/// test so the streaming path can validate once — against just the
/// Patient/Group documents the references name — then apply the filter one
/// document at a time without materialising the full corpus.
pub struct CompartmentFilter {
    targets: std::collections::HashSet<String>,
    group_refs: Vec<String>,
    fhir_version: FhirVersion,
}

/// Splits a compartment `patient=` / `group=` reference into its canonical
/// `Type/id` form and the bare resource id it names.
///
/// References arrive either fully qualified (`Patient/p1`) or as a bare id
/// (`p1`); a versioned reference (`Patient/p1/_history/2`) names the same
/// resource. The id is `None` only for a reference that names no id at all
/// (`""` / `"Patient/"`), which cannot resolve and is reported as absent.
fn canonical_compartment_ref(reference: &str, resource_type: &str) -> (String, Option<String>) {
    let prefix = format!("{}/", resource_type);
    let canonical = if reference.starts_with(&prefix) {
        reference.to_string()
    } else {
        format!("{}{}", prefix, reference)
    };
    let id = canonical
        .strip_prefix(&prefix)
        .and_then(|rest| rest.split('/').next())
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    (canonical, id)
}

/// Returns the distinct resource ids named by a set of compartment references,
/// in first-seen order.
///
/// Lets a caller fetch exactly the `resource_type` documents that
/// [`CompartmentFilter::build`] needs — by id, rather than by scanning the
/// type — so filter setup stays proportional to the number of references
/// instead of to the corpus.
pub fn compartment_reference_ids(refs: &[String], resource_type: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut ids = Vec::new();
    for reference in refs {
        if let (_, Some(id)) = canonical_compartment_ref(reference, resource_type)
            && seen.insert(id.clone())
        {
            ids.push(id);
        }
    }
    ids
}

impl CompartmentFilter {
    /// Builds the filter from the supporting Patient/Group resources.
    ///
    /// Validates that every patient and group reference resolves to a resource
    /// in `supporting`, then constructs the effective `Patient/{id}` target set.
    /// Errors identically to [`filter_resources_by_patient_and_group`].
    ///
    /// `supporting` need only contain the Patient and Group documents that
    /// `patient_refs` / `group_refs` actually name — validation is a point
    /// lookup per reference and a Group's members are read off that Group, so
    /// nothing here consumes the rest of either collection. Callers that can
    /// fetch by id should use [`compartment_reference_ids`] and pass just those
    /// documents; the whole-collection slice that
    /// [`filter_resources_by_patient_and_group`] passes is a superset, not a
    /// requirement.
    pub fn build(
        patient_refs: &[String],
        group_refs: &[String],
        supporting: &[serde_json::Value],
        fhir_version: FhirVersion,
    ) -> Result<Self, SofError> {
        use std::collections::HashSet;

        let mut absent: Vec<String> = Vec::new();
        for (refs, resource_type) in [(patient_refs, "Patient"), (group_refs, "Group")] {
            for reference in refs {
                let (canonical, id) = canonical_compartment_ref(reference, resource_type);
                let found = id
                    .map(|id| {
                        supporting.iter().any(|res| {
                            res.get("resourceType").and_then(|v| v.as_str()) == Some(resource_type)
                                && res.get("id").and_then(|v| v.as_str()) == Some(id.as_str())
                        })
                    })
                    .unwrap_or(false);
                if !found {
                    absent.push(canonical);
                }
            }
        }
        if !absent.is_empty() {
            return Err(SofError::ReferencedResourceNotFound(format!(
                "{} not found in supplied resources",
                absent.join(", ")
            )));
        }

        let mut targets: HashSet<String> = patient_refs
            .iter()
            .map(|r| canonical_compartment_ref(r, "Patient").0)
            .collect();

        if !group_refs.is_empty() {
            targets.extend(compartment::resolve_group_members_to_patient_refs(
                group_refs, supporting,
            ));
        }

        Ok(Self {
            targets,
            group_refs: group_refs.to_vec(),
            fhir_version,
        })
    }

    /// Returns `true` when the filter has no effective patient targets.
    ///
    /// This happens when all supplied groups resolved to zero Patient members.
    /// The targets themselves were present (they passed absent-target validation),
    /// so this is an empty-but-valid result: every resource fails the filter.
    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    /// Tests whether `resource` is in the effective patient compartment.
    ///
    /// A Group whose `Group/{id}` was requested directly is a first-class
    /// compartment member and skips the FHIRPath scan. Every other resource —
    /// *including* a Group that was not requested directly — goes through
    /// [`compartment::resource_in_patient_compartment`]. That fall-through
    /// matters for Group specifically: `Group` is in the patient
    /// CompartmentDefinition via `member`, so a Group listing a target patient
    /// as a member is in that patient's compartment even though it was never
    /// named in `group_refs`.
    pub fn apply(&self, resource: &serde_json::Value) -> Result<bool, SofError> {
        if self.targets.is_empty() {
            return Ok(false);
        }

        if resource.get("resourceType").and_then(|v| v.as_str()) == Some("Group")
            && resource
                .get("id")
                .and_then(|v| v.as_str())
                .map(|id| {
                    self.group_refs
                        .iter()
                        .any(|g| g == &format!("Group/{}", id) || g == id)
                })
                .unwrap_or(false)
        {
            return Ok(true);
        }

        compartment::resource_in_patient_compartment(resource, &self.targets, self.fhir_version)
    }
}

/// Filters raw FHIR resource JSON by patient and/or group references using
/// the FHIR `CompartmentDefinition-patient` spec data.
///
/// Per the SQL-on-FHIR v2 `$viewdefinition-run` spec, `patient` is `0..1`
/// and `group` is `0..*`; both arguments accept slices and multiple values
/// are unioned. `group_refs` are resolved against any `Group` resources
/// found in `resources` (the `member.entity` Patient references contribute
/// to the effective patient-compartment set).
///
/// The compartment scan uses
/// `helios_fhir::compartment_expressions::{r4,r4b,r5,r6}::get_compartment_param_expressions`
/// — a compile-time join of `CompartmentDefinition-patient.json` against
/// `search-parameters.json` — to enumerate the spec-defined `(name,
/// FHIRPath-expression)` pairs that link a resource type to the `Patient`
/// compartment. Each expression is evaluated against the resource and the
/// resulting `Reference`(s) are matched against the requested patient set.
/// This replaces the prior hand-rolled `(subject|patient)` allowlist
/// (audit item #3) without any runtime data-file dependency.
///
/// **Absent-target handling (SoF v2 spec):** any `patient` / `group` reference
/// that does not resolve against the supplied resources is a hard error,
/// returned as [`SofError::ReferencedResourceNotFound`]. Callers surface this
/// as `400 Bad Request` + an `OperationOutcome` per the spec's error table.
/// Previously this path emitted a `Warning: 199` HTTP header and continued
/// with a (possibly empty) result; the warning-header behavior was
/// removed to align with the spec.
pub fn filter_resources_by_patient_and_group(
    resources: Vec<serde_json::Value>,
    patient_refs: &[String],
    group_refs: &[String],
    fhir_version: FhirVersion,
) -> Result<Vec<serde_json::Value>, SofError> {
    if patient_refs.is_empty() && group_refs.is_empty() {
        return Ok(resources);
    }
    let filter = CompartmentFilter::build(patient_refs, group_refs, &resources, fhir_version)?;
    if filter.is_empty() {
        return Ok(Vec::new());
    }
    resources
        .into_iter()
        .filter_map(|r| match filter.apply(&r) {
            Ok(true) => Some(Ok(r)),
            Ok(false) => None,
            Err(e) => Some(Err(e)),
        })
        .collect()
}

/// Filters raw FHIR resource JSON by their `meta.lastUpdated` timestamp,
/// returning only resources whose `lastUpdated` is at or after `since`: the
/// same inclusive boundary as `_lastUpdated=ge` and the SQLite, PostgreSQL and
/// MongoDB SQL-on-FHIR runners (#1803). Resources whose `meta.lastUpdated` is
/// missing or not RFC 3339 are excluded.
pub fn filter_resources_by_since(
    resources: Vec<serde_json::Value>,
    since: DateTime<Utc>,
) -> Result<Vec<serde_json::Value>, SofError> {
    Ok(resources
        .into_iter()
        .filter(|resource| {
            resource
                .get("meta")
                .and_then(|m| m.get("lastUpdated"))
                .and_then(|lu| lu.as_str())
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|t| t.with_timezone(&Utc) >= since)
                .unwrap_or(false)
        })
        .collect())
}

/// Configuration options for Parquet file generation.
#[derive(Debug, Clone)]
pub struct ParquetOptions {
    /// Target row group size in MB (64-1024)
    pub row_group_size_mb: u32,
    /// Target page size in KB (64-8192)
    pub page_size_kb: u32,
    /// Compression algorithm (none, snappy, gzip, lz4, brotli, zstd)
    pub compression: String,
    /// Maximum file size in MB (splits output when exceeded)
    pub max_file_size_mb: Option<u32>,
}

impl Default for ParquetOptions {
    fn default() -> Self {
        Self {
            row_group_size_mb: 256,
            page_size_kb: 1024,
            compression: "snappy".to_string(),
            max_file_size_mb: None,
        }
    }
}

/// Options for filtering and controlling ViewDefinition execution
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// Keep only resources whose `meta.lastUpdated` is at or after this instant
    pub since: Option<DateTime<Utc>>,
    /// Limit the number of results
    pub limit: Option<usize>,
    /// Page number for pagination (1-based)
    pub page: Option<usize>,
    /// Parquet-specific configuration options
    pub parquet_options: Option<ParquetOptions>,
}

// =============================================================================
// Streaming/Chunked Processing Types
// =============================================================================

/// Configuration for chunked NDJSON processing.
///
/// Controls how NDJSON files are read and processed in chunks to reduce
/// memory usage when handling large files.
///
/// # Examples
///
/// ```rust
/// use helios_sof::ChunkConfig;
///
/// // Default configuration (1000 resources per chunk)
/// let config = ChunkConfig::default();
///
/// // Custom configuration for memory-constrained environments
/// let config = ChunkConfig {
///     chunk_size: 100,
///     skip_invalid_lines: true,
/// };
/// ```
#[derive(Debug, Clone)]
pub struct ChunkConfig {
    /// Number of resources to process per chunk.
    /// Default: 1000 (approximately 10MB memory usage per chunk)
    pub chunk_size: usize,
    /// If true, skip lines that fail to parse as valid JSON.
    /// If false (default), return an error on the first invalid line.
    pub skip_invalid_lines: bool,
}

impl Default for ChunkConfig {
    fn default() -> Self {
        Self {
            chunk_size: 1000,
            skip_invalid_lines: false,
        }
    }
}

/// A chunk of parsed FHIR resources from an NDJSON file.
///
/// Represents a batch of resources that have been read and parsed,
/// ready for processing through a ViewDefinition.
#[derive(Debug)]
pub struct ResourceChunk {
    /// The parsed FHIR resources in this chunk
    pub resources: Vec<serde_json::Value>,
    /// Zero-based index of this chunk (0, 1, 2, ...)
    pub chunk_index: usize,
    /// True if this is the last chunk in the file
    pub is_last: bool,
}

/// Result from processing a single chunk of resources.
///
/// Contains the output rows generated from processing one chunk,
/// along with metadata about the chunk position.
#[derive(Debug, Clone)]
pub struct ChunkedResult {
    /// Column names (same for all chunks)
    pub columns: Vec<String>,
    /// Processed rows from this chunk
    pub rows: Vec<ProcessedRow>,
    /// Zero-based index of this chunk
    pub chunk_index: usize,
    /// True if this is the last chunk
    pub is_last: bool,
    /// Number of resources that were in the input chunk
    pub resources_in_chunk: usize,
}

/// Statistics from chunked processing.
///
/// Provides summary information about a completed chunked processing run.
#[derive(Debug, Clone, Default)]
pub struct ProcessingStats {
    /// Total number of lines read from the NDJSON file
    pub total_lines_read: usize,
    /// Number of FHIR resources successfully processed
    pub resources_processed: usize,
    /// Number of output rows generated
    pub output_rows: usize,
    /// Number of lines skipped due to parse errors (when skip_invalid_lines is true)
    pub skipped_lines: usize,
    /// Number of chunks processed
    pub chunks_processed: usize,
}

/// Reads NDJSON files in chunks, yielding parsed resources.
///
/// This iterator reads an NDJSON file line by line, collecting resources
/// into chunks of the configured size. Each iteration yields a `ResourceChunk`
/// containing up to `chunk_size` parsed FHIR resources.
///
/// # Examples
///
/// ```rust,no_run
/// use helios_sof::{NdjsonChunkReader, ChunkConfig};
/// use std::io::BufReader;
/// use std::fs::File;
///
/// let file = File::open("patients.ndjson").unwrap();
/// let reader = BufReader::new(file);
/// let config = ChunkConfig::default();
///
/// let mut chunk_reader = NdjsonChunkReader::new(reader, config);
///
/// while let Some(result) = chunk_reader.next() {
///     match result {
///         Ok(chunk) => {
///             println!("Chunk {}: {} resources", chunk.chunk_index, chunk.resources.len());
///         }
///         Err(e) => {
///             eprintln!("Error reading chunk: {}", e);
///             break;
///         }
///     }
/// }
/// ```
pub struct NdjsonChunkReader<R: BufRead> {
    reader: R,
    config: ChunkConfig,
    current_chunk: usize,
    finished: bool,
    line_buffer: String,
    line_number: usize,
    /// Resource type filter - only include resources of this type
    resource_type_filter: Option<String>,
    /// Number of lines skipped due to invalid JSON
    skipped_lines: usize,
}

impl<R: BufRead> NdjsonChunkReader<R> {
    /// Create a new NDJSON chunk reader with the given configuration.
    pub fn new(reader: R, config: ChunkConfig) -> Self {
        Self {
            reader,
            config,
            current_chunk: 0,
            finished: false,
            line_buffer: String::new(),
            line_number: 0,
            resource_type_filter: None,
            skipped_lines: 0,
        }
    }

    /// Set a resource type filter to only include resources of a specific type.
    ///
    /// This is useful when processing NDJSON files that contain multiple resource types.
    pub fn with_resource_type_filter(mut self, resource_type: Option<String>) -> Self {
        self.resource_type_filter = resource_type;
        self
    }

    /// Get the total number of lines read so far.
    pub fn lines_read(&self) -> usize {
        self.line_number
    }

    /// Get the number of lines skipped due to invalid JSON.
    pub fn skipped_lines(&self) -> usize {
        self.skipped_lines
    }
}

impl<R: BufRead> Iterator for NdjsonChunkReader<R> {
    type Item = Result<ResourceChunk, SofError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.finished {
            return None;
        }

        let mut resources = Vec::with_capacity(self.config.chunk_size);

        while resources.len() < self.config.chunk_size {
            self.line_buffer.clear();
            match self.reader.read_line(&mut self.line_buffer) {
                Ok(0) => {
                    // EOF reached
                    self.finished = true;
                    break;
                }
                Ok(_) => {
                    self.line_number += 1;
                    let line = self.line_buffer.trim();

                    // Skip empty lines
                    if line.is_empty() {
                        continue;
                    }

                    // Parse the JSON
                    match serde_json::from_str::<serde_json::Value>(line) {
                        Ok(value) => {
                            // Apply resource type filter if set
                            if let Some(ref filter) = self.resource_type_filter {
                                let resource_type =
                                    value.get("resourceType").and_then(|v| v.as_str());
                                if resource_type != Some(filter.as_str()) {
                                    continue;
                                }
                            }
                            resources.push(value);
                        }
                        Err(e) => {
                            if self.config.skip_invalid_lines {
                                // Skip this line and continue
                                self.skipped_lines += 1;
                                continue;
                            } else {
                                return Some(Err(SofError::InvalidSourceContent(format!(
                                    "Invalid JSON at line {}: {}",
                                    self.line_number, e
                                ))));
                            }
                        }
                    }
                }
                Err(e) => {
                    return Some(Err(SofError::IoError(e)));
                }
            }
        }

        // If we have no resources and we're finished, don't return an empty chunk
        if resources.is_empty() && self.finished {
            return None;
        }

        let chunk = ResourceChunk {
            resources,
            chunk_index: self.current_chunk,
            is_last: self.finished,
        };
        self.current_chunk += 1;

        Some(Ok(chunk))
    }
}

/// Pre-validated ViewDefinition for efficient reuse across multiple chunks.
///
/// This struct caches the validation and constant extraction from a ViewDefinition,
/// allowing efficient processing of multiple chunks without re-validating each time.
///
/// One prepared view is one run: terminology lookups (`memberOf()`, `%terminologies`) made
/// while processing its chunks share one cache and one `FHIRPATH_TERMINOLOGY_MAX_CALLS`
/// budget. That state lives as long as the prepared view and its clones, so build a new
/// one per run. A lookup that failed for a lasting reason (a 4xx answer, an invalid body) is
/// answered from that cache too; a transient failure (timeout, connection error, a
/// response body that could not be read, 408, or 5xx except 501 and except a 503 that
/// carries `Retry-After`) is not cached, so the next identical lookup sends the request
/// again and counts against the budget again. A rate-limited answer (429, or 503 with
/// `Retry-After`) is held until the server's retry time (default 1 s, at most 60 s) and is
/// neither re-sent nor counted before then.
///
/// # Examples
///
/// ```rust,no_run
/// use helios_sof::{PreparedViewDefinition, SofViewDefinition, ResourceChunk};
///
/// # #[cfg(feature = "R4")]
/// # {
/// // Parse and prepare ViewDefinition once
/// let view_json: serde_json::Value = serde_json::from_str(r#"{
///     "resourceType": "ViewDefinition",
///     "resource": "Patient",
///     "select": [{"column": [{"name": "id", "path": "id"}]}]
/// }"#).unwrap();
/// let view_def: helios_fhir::r4::ViewDefinition = serde_json::from_value(view_json).unwrap();
/// let sof_view = SofViewDefinition::R4(view_def);
///
/// let prepared = PreparedViewDefinition::new(sof_view).unwrap();
///
/// // Process multiple chunks efficiently
/// // for chunk in chunk_iterator {
/// //     let result = prepared.process_chunk(chunk)?;
/// //     // ... handle result
/// // }
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct PreparedViewDefinition {
    view_definition: SofViewDefinition,
    target_resource_type: String,
    variables: HashMap<String, EvaluationResult>,
    column_names: Vec<String>,
    /// Terminology session shared by every chunk this prepared view processes (#1802).
    terminology_session: std::sync::Arc<TerminologySession>,
    /// The server's own base URL; see [`Self::with_local_base_url`].
    local_base_url: Option<std::sync::Arc<str>>,
}

impl PreparedViewDefinition {
    /// Create a new PreparedViewDefinition by validating and extracting metadata.
    ///
    /// This performs all validation upfront so that chunk processing is efficient.
    pub fn new(view_definition: SofViewDefinition) -> Result<Self, SofError> {
        // Reject an unknown or incompatible `ansi/type` column tag up front, so
        // every path that prepares a view (chunked NDJSON, the in-process
        // runner, ...) fails the same way as the buffered formatters.
        view_definition.try_declared_columns()?;
        // Extract target resource type and column names based on version
        let (target_resource_type, variables, column_names) = match &view_definition {
            #[cfg(feature = "R4")]
            SofViewDefinition::R4(vd) => {
                validate_view_definition(vd)?;
                let vars = extract_view_definition_constants(vd)?;
                let resource_type = vd
                    .resource()
                    .ok_or_else(|| {
                        SofError::InvalidViewDefinition("Resource type is required".to_string())
                    })?
                    .to_string();
                let mut columns = Vec::new();
                if let Some(selects) = vd.select() {
                    collect_all_columns(selects, &mut columns)?;
                }
                (resource_type, vars, columns)
            }
            #[cfg(feature = "R4B")]
            SofViewDefinition::R4B(vd) => {
                validate_view_definition(vd)?;
                let vars = extract_view_definition_constants(vd)?;
                let resource_type = vd
                    .resource()
                    .ok_or_else(|| {
                        SofError::InvalidViewDefinition("Resource type is required".to_string())
                    })?
                    .to_string();
                let mut columns = Vec::new();
                if let Some(selects) = vd.select() {
                    collect_all_columns(selects, &mut columns)?;
                }
                (resource_type, vars, columns)
            }
            #[cfg(feature = "R5")]
            SofViewDefinition::R5(vd) => {
                validate_view_definition(vd)?;
                let vars = extract_view_definition_constants(vd)?;
                let resource_type = vd
                    .resource()
                    .ok_or_else(|| {
                        SofError::InvalidViewDefinition("Resource type is required".to_string())
                    })?
                    .to_string();
                let mut columns = Vec::new();
                if let Some(selects) = vd.select() {
                    collect_all_columns(selects, &mut columns)?;
                }
                (resource_type, vars, columns)
            }
            #[cfg(feature = "R6")]
            SofViewDefinition::R6(vd) => {
                validate_view_definition(vd)?;
                let vars = extract_view_definition_constants(vd)?;
                let resource_type = vd
                    .resource()
                    .ok_or_else(|| {
                        SofError::InvalidViewDefinition("Resource type is required".to_string())
                    })?
                    .to_string();
                let mut columns = Vec::new();
                if let Some(selects) = vd.select() {
                    collect_all_columns(selects, &mut columns)?;
                }
                (resource_type, vars, columns)
            }
        };

        Ok(Self {
            view_definition,
            target_resource_type,
            variables,
            column_names,
            terminology_session: std::sync::Arc::new(TerminologySession::default()),
            local_base_url: None,
        })
    }

    /// Sets the base URL of the server the processed resources are stored on,
    /// such as `https://example.org/fhir`.
    ///
    /// `resolve()` then reads an absolute reference `<base>/Type/id` as the
    /// relative `Type/id`. Without it, an absolute reference resolves only to a
    /// resource fetched from that exact URL (#3214).
    pub fn with_local_base_url(mut self, base_url: impl Into<std::sync::Arc<str>>) -> Self {
        self.local_base_url = Some(base_url.into());
        self
    }

    /// Get the column names that will be produced by this ViewDefinition.
    pub fn columns(&self) -> &[String] {
        &self.column_names
    }

    /// Get the target resource type for this ViewDefinition.
    pub fn target_resource_type(&self) -> &str {
        &self.target_resource_type
    }

    /// Process a chunk of resources through this ViewDefinition.
    ///
    /// Returns a `ChunkedResult` containing the rows generated from the chunk.
    /// Uses parallel processing via rayon for improved throughput.
    pub fn process_chunk(&self, chunk: ResourceChunk) -> Result<ChunkedResult, SofError> {
        self.process_chunk_with_external(chunk, Vec::<ExternalResource>::new())
    }

    /// Like [`Self::process_chunk`], but folds `external` resources into this
    /// chunk's resolution pool. Used by the streaming remote-`resolve()` driver
    /// ([`process_ndjson_chunked_remote`]) to inject resources prefetched from
    /// trusted servers for references found in the chunk.
    pub fn process_chunk_with_external<E: Into<ExternalResource>>(
        &self,
        chunk: ResourceChunk,
        external: Vec<E>,
    ) -> Result<ChunkedResult, SofError> {
        // Build the resolution pool for `resolve()` from the resources in this chunk
        // plus any remotely-prefetched `external` resources.
        //
        // NOTE: in-bundle resolution in the streaming path is limited to the
        // *current chunk* — a reference to a resource in another chunk of the same
        // input cannot be resolved locally (it falls back to a typed stub / empty).
        // Remote references (to allowlisted trusted servers) are resolved via the
        // `external` resources prefetched per chunk with a cross-chunk cache. The
        // non-streaming Bundle path resolves across the entire bundle.
        let version = self.view_definition.version();
        let pool: Vec<helios_fhir::FhirResource> = chunk
            .resources
            .iter()
            .filter_map(|json| parse_json_to_fhir_resource(json.clone(), version).ok())
            .collect();
        let mut resolution_scope = ResolutionScope::new(pool, Vec::new(), external);
        resolution_scope.local_base_url = self.local_base_url.clone();

        let limits = run_limits::current();

        // Process resources in parallel using rayon
        let results: Result<Vec<Vec<ProcessedRow>>, SofError> = chunk
            .resources
            .par_iter()
            .filter_map(|resource_json| {
                // Check resource type matches
                let resource_type = resource_json
                    .get("resourceType")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");

                if resource_type != self.target_resource_type {
                    None
                } else {
                    // Process single resource based on version
                    Some(run_limits::scope(limits.clone(), || {
                        run_limits::check_cancelled()?;
                        self.process_single_resource(resource_json, &resolution_scope)
                    }))
                }
            })
            .collect();

        // Flatten results from all resources
        let all_rows: Vec<ProcessedRow> = results?.into_iter().flatten().collect();

        Ok(ChunkedResult {
            columns: self.column_names.clone(),
            rows: all_rows,
            chunk_index: chunk.chunk_index,
            is_last: chunk.is_last,
            resources_in_chunk: chunk.resources.len(),
        })
    }

    /// Process a single resource JSON value through the ViewDefinition.
    fn process_single_resource(
        &self,
        resource_json: &serde_json::Value,
        resolution_scope: &ResolutionScope,
    ) -> Result<Vec<ProcessedRow>, SofError> {
        match &self.view_definition {
            #[cfg(feature = "R4")]
            SofViewDefinition::R4(vd) => {
                self.process_single_resource_generic(vd, resource_json, resolution_scope)
            }
            #[cfg(feature = "R4B")]
            SofViewDefinition::R4B(vd) => {
                self.process_single_resource_generic(vd, resource_json, resolution_scope)
            }
            #[cfg(feature = "R5")]
            SofViewDefinition::R5(vd) => {
                self.process_single_resource_generic(vd, resource_json, resolution_scope)
            }
            #[cfg(feature = "R6")]
            SofViewDefinition::R6(vd) => {
                self.process_single_resource_generic(vd, resource_json, resolution_scope)
            }
        }
    }

    fn process_single_resource_generic<VD>(
        &self,
        view_definition: &VD,
        resource_json: &serde_json::Value,
        resolution_scope: &ResolutionScope,
    ) -> Result<Vec<ProcessedRow>, SofError>
    where
        VD: ViewDefinitionTrait,
        VD::Select: ViewDefinitionSelectTrait,
    {
        // Create evaluation context from JSON by parsing into typed FhirResource
        let fhir_resource =
            parse_json_to_fhir_resource(resource_json.clone(), self.view_definition.version())?;
        let mut context = EvaluationContext::new(vec![fhir_resource]);
        // ViewDefinition paths are user-authored: report a typo'd leading identifier.
        context.set_unresolved_identifier_policy(UnresolvedIdentifierPolicy::Error);
        // Expose the chunk-wide pool so `resolve()` can reach sibling resources.
        resolution_scope.install(&mut context);
        context.set_terminology_session(std::sync::Arc::clone(&self.terminology_session));

        // Add variables to the context
        for (name, value) in &self.variables {
            context.set_variable_result(name, value.clone());
        }

        // Apply where clauses
        if let Some(where_clauses) = view_definition.where_clauses() {
            for where_clause in where_clauses {
                let path = where_clause.path().ok_or_else(|| {
                    SofError::InvalidViewDefinition("Where clause path is required".to_string())
                })?;

                match evaluate_expression(path, &context) {
                    Ok(result) => {
                        if !can_be_coerced_to_boolean(&result) {
                            return Err(SofError::InvalidViewDefinition(format!(
                                "Where clause path '{}' returns type '{}' which cannot be used as a boolean condition.",
                                path,
                                result.type_name()
                            )));
                        }
                        if !is_truthy(&result) {
                            // Resource doesn't match where clause, return empty rows
                            return Ok(Vec::new());
                        }
                    }
                    Err(e) => {
                        return Err(SofError::FhirPathError(format!(
                            "Error evaluating where clause '{}': {}",
                            path, e
                        )));
                    }
                }
            }
        }

        // Generate rows
        let select_clauses = view_definition.select().ok_or_else(|| {
            SofError::InvalidViewDefinition("At least one select clause is required".to_string())
        })?;

        let mut all_columns = self.column_names.clone();
        generate_row_combinations(&context, select_clauses, &mut all_columns, &self.variables)
    }
}

/// Iterator that combines NDJSON reading with ViewDefinition processing.
///
/// This iterator reads chunks from an NDJSON file and processes them
/// through a ViewDefinition, yielding `ChunkedResult` for each chunk.
///
/// # Examples
///
/// ```rust,no_run
/// use helios_sof::{NdjsonChunkIterator, SofViewDefinition, ChunkConfig};
/// use std::io::BufReader;
/// use std::fs::File;
///
/// # #[cfg(feature = "R4")]
/// # {
/// // Set up ViewDefinition
/// let view_json: serde_json::Value = serde_json::from_str(r#"{
///     "resourceType": "ViewDefinition",
///     "resource": "Patient",
///     "select": [{"column": [{"name": "id", "path": "id"}]}]
/// }"#).unwrap();
/// let view_def: helios_fhir::r4::ViewDefinition = serde_json::from_value(view_json).unwrap();
/// let sof_view = SofViewDefinition::R4(view_def);
///
/// // Process file in chunks
/// let file = File::open("patients.ndjson").unwrap();
/// let reader = BufReader::new(file);
///
/// let iterator = NdjsonChunkIterator::new(sof_view, reader, ChunkConfig::default()).unwrap();
///
/// for result in iterator {
///     match result {
///         Ok(chunk_result) => {
///             println!("Chunk {}: {} rows", chunk_result.chunk_index, chunk_result.rows.len());
///         }
///         Err(e) => {
///             eprintln!("Error: {}", e);
///             break;
///         }
///     }
/// }
/// # }
/// ```
pub struct NdjsonChunkIterator<R: BufRead> {
    reader: NdjsonChunkReader<R>,
    prepared_vd: PreparedViewDefinition,
}

impl<R: BufRead> NdjsonChunkIterator<R> {
    /// Create a new chunk iterator from a ViewDefinition and NDJSON reader.
    pub fn new(
        view_definition: SofViewDefinition,
        reader: R,
        config: ChunkConfig,
    ) -> Result<Self, SofError> {
        let prepared_vd = PreparedViewDefinition::new(view_definition)?;
        let resource_type = prepared_vd.target_resource_type().to_string();
        let chunk_reader =
            NdjsonChunkReader::new(reader, config).with_resource_type_filter(Some(resource_type));

        Ok(Self {
            reader: chunk_reader,
            prepared_vd,
        })
    }

    /// Get the column names that will be produced by this iterator.
    pub fn columns(&self) -> &[String] {
        self.prepared_vd.columns()
    }

    /// Get the total number of lines read so far.
    pub fn lines_read(&self) -> usize {
        self.reader.lines_read()
    }

    /// Get the number of lines skipped due to invalid JSON.
    pub fn skipped_lines(&self) -> usize {
        self.reader.skipped_lines()
    }
}

impl<R: BufRead> Iterator for NdjsonChunkIterator<R> {
    type Item = Result<ChunkedResult, SofError>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.reader.next()? {
            Ok(chunk) => Some(self.prepared_vd.process_chunk(chunk)),
            Err(e) => Some(Err(e)),
        }
    }
}

// =============================================================================
// Streaming Output Functions
// =============================================================================

/// Write CSV header row.
fn write_csv_header<W: Write>(columns: &[String], writer: &mut W) -> Result<(), SofError> {
    let mut wtr = csv::Writer::from_writer(writer);
    wtr.write_record(csv_header_cells(columns).iter().map(|c| c.as_ref()))?;
    wtr.flush()?;
    Ok(())
}

/// Write CSV rows from a chunk (no header).
fn write_csv_chunk<W: Write>(result: &ChunkedResult, writer: &mut W) -> Result<(), SofError> {
    let mut wtr = csv::Writer::from_writer(writer);

    for row in &result.rows {
        let record: Vec<String> = row.values.iter().map(|v| csv_field(v.as_ref())).collect();
        wtr.write_record(&record)?;
    }

    wtr.flush()?;
    Ok(())
}

/// Write NDJSON rows from a chunk.
fn write_ndjson_chunk<W: Write>(result: &ChunkedResult, writer: &mut W) -> Result<(), SofError> {
    for row in &result.rows {
        let mut row_obj = serde_json::Map::new();
        for (i, column) in result.columns.iter().enumerate() {
            let value = row
                .values
                .get(i)
                .and_then(|v| v.as_ref())
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            row_obj.insert(column.clone(), value);
        }
        let line = serde_json::to_string(&serde_json::Value::Object(row_obj))?;
        writer.write_all(line.as_bytes())?;
        writer.write_all(b"\n")?;
    }

    Ok(())
}

/// Process an NDJSON input stream and write output incrementally.
///
/// This is the main entry point for streaming/chunked NDJSON processing.
/// It reads the input in chunks, processes each chunk through the ViewDefinition,
/// and writes the output incrementally to the writer.
///
/// # Arguments
///
/// * `view_definition` - The ViewDefinition to execute
/// * `input` - A buffered reader for the NDJSON input
/// * `output` - A writer for the output (file, stdout, etc.)
/// * `content_type` - The desired output format (CSV, NDJSON, JSON)
/// * `config` - Configuration for chunk processing
///
/// # Returns
///
/// Statistics about the processing run, including row counts and chunk counts.
///
/// # Examples
///
/// ```rust,no_run
/// use helios_sof::{process_ndjson_chunked, SofViewDefinition, ContentType, ChunkConfig};
/// use std::io::{BufReader, BufWriter};
/// use std::fs::File;
///
/// # #[cfg(feature = "R4")]
/// # {
/// // Set up ViewDefinition
/// let view_json: serde_json::Value = serde_json::from_str(r#"{
///     "resourceType": "ViewDefinition",
///     "resource": "Patient",
///     "select": [{"column": [{"name": "id", "path": "id"}]}]
/// }"#).unwrap();
/// let view_def: helios_fhir::r4::ViewDefinition = serde_json::from_value(view_json).unwrap();
/// let sof_view = SofViewDefinition::R4(view_def);
///
/// // Process file
/// let input = BufReader::new(File::open("patients.ndjson").unwrap());
/// let mut output = BufWriter::new(File::create("output.csv").unwrap());
///
/// let stats = process_ndjson_chunked(
///     sof_view,
///     input,
///     &mut output,
///     ContentType::CsvWithHeader,
///     ChunkConfig::default(),
/// ).unwrap();
///
/// println!("Processed {} resources, {} output rows",
///     stats.resources_processed, stats.output_rows);
/// # }
/// ```
///
/// # Errors
///
/// Returns an error if:
/// - The ViewDefinition is invalid
/// - The input contains invalid JSON (when `skip_invalid_lines` is false)
/// - Writing to the output fails
/// - Parquet format is requested (not supported for streaming)
pub fn process_ndjson_chunked<R: BufRead, W: Write>(
    view_definition: SofViewDefinition,
    input: R,
    mut output: W,
    content_type: ContentType,
    config: ChunkConfig,
) -> Result<ProcessingStats, SofError> {
    // Validate content type supports streaming
    reject_columnar_for_streaming(content_type)?;

    let mut iterator = NdjsonChunkIterator::new(view_definition, input, config)?;
    let columns = iterator.columns().to_vec();

    let mut stats = ProcessingStats::default();
    let mut is_first_chunk = true;

    // Write header if needed
    if content_type == ContentType::CsvWithHeader {
        write_csv_header(&columns, &mut output)?;
    }

    // For JSON output, we need special handling to create a valid array
    if content_type == ContentType::Json {
        output.write_all(b"[\n")?;
    }

    for result in iterator.by_ref() {
        let chunk_result = result?;

        stats.resources_processed += chunk_result.resources_in_chunk;
        stats.output_rows += chunk_result.rows.len();
        stats.chunks_processed += 1;

        write_chunk_output(
            &chunk_result,
            content_type,
            &mut output,
            &mut is_first_chunk,
        )?;
        output.flush()?;
    }

    // Close JSON array if needed
    if content_type == ContentType::Json {
        output.write_all(b"\n]")?;
    }

    output.flush()?;

    // Update stats with line/skip counts from the iterator
    stats.total_lines_read = iterator.lines_read();
    stats.skipped_lines = iterator.skipped_lines();

    Ok(stats)
}

/// Writes one chunk's rows in the requested streaming format. Shared by the sync
/// ([`process_ndjson_chunked`]) and remote ([`process_ndjson_chunked_remote`])
/// drivers. `is_first_chunk` is consulted (and cleared) only for JSON, to manage
/// inter-row commas across chunks.
fn write_chunk_output<W: Write>(
    chunk_result: &ChunkedResult,
    content_type: ContentType,
    output: &mut W,
    is_first_chunk: &mut bool,
) -> Result<(), SofError> {
    match content_type {
        ContentType::Csv | ContentType::CsvWithHeader => {
            write_csv_chunk(chunk_result, output)?;
        }
        ContentType::NdJson => {
            write_ndjson_chunk(chunk_result, output)?;
        }
        ContentType::Json => {
            // Write JSON rows with proper comma handling
            for (i, row) in chunk_result.rows.iter().enumerate() {
                if !*is_first_chunk || i > 0 {
                    output.write_all(b",\n")?;
                }

                let mut row_obj = serde_json::Map::new();
                for (j, column) in chunk_result.columns.iter().enumerate() {
                    let value = row
                        .values
                        .get(j)
                        .and_then(|v| v.as_ref())
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    row_obj.insert(column.clone(), value);
                }
                let json = serde_json::to_string_pretty(&serde_json::Value::Object(row_obj))?;
                output.write_all(json.as_bytes())?;
            }
        }
        // Caller rejects columnar formats via reject_columnar_for_streaming
        ContentType::Parquet | ContentType::ArrowIpc => unreachable!(),
    }

    *is_first_chunk = false;
    Ok(())
}

/// The columnar formats need the full result (or a stateful writer holding the
/// schema) and are not supported by the chunk-at-a-time NDJSON drivers.
fn reject_columnar_for_streaming(content_type: ContentType) -> Result<(), SofError> {
    match content_type {
        ContentType::Parquet => Err(SofError::UnsupportedContentType(
            "Parquet output is not supported for streaming. Use batch processing instead."
                .to_string(),
        )),
        ContentType::ArrowIpc => Err(SofError::UnsupportedContentType(
            "Arrow IPC output is not supported for streaming. Use batch processing instead."
                .to_string(),
        )),
        _ => Ok(()),
    }
}

/// Streaming NDJSON processing with remote `resolve()` enabled.
///
/// Like [`process_ndjson_chunked`], but for each chunk it prefetches references
/// pointing at trusted (allowlisted) servers and folds them into that chunk's
/// resolution pool before row generation. A single [`RemoteResolver`] is shared
/// across all chunks, so a reference recurring across chunks is fetched once
/// (bounded LRU cache) and `SOF_RESOLVE_MAX_FETCHES` is a **per-stream** cap.
///
/// In-bundle resolution remains per-chunk (a reference to a resource in another
/// chunk of the same input is not resolved locally). When `remote_config` is
/// inactive this is equivalent to [`process_ndjson_chunked`].
pub async fn process_ndjson_chunked_remote<R: BufRead, W: Write>(
    view_definition: SofViewDefinition,
    input: R,
    mut output: W,
    content_type: ContentType,
    config: ChunkConfig,
    remote_config: &RemoteResolveConfig,
) -> Result<ProcessingStats, SofError> {
    reject_columnar_for_streaming(content_type)?;

    let version = view_definition.version();
    let prepared = PreparedViewDefinition::new(view_definition)?;
    let resource_type = prepared.target_resource_type().to_string();
    let columns = prepared.columns().to_vec();
    let mut reader =
        NdjsonChunkReader::new(input, config).with_resource_type_filter(Some(resource_type));

    // One resolver for the whole stream: cross-chunk cache + per-stream fetch cap.
    let resolver = remote_fetch::RemoteResolver::new(remote_config.clone());
    let active = remote_config.is_active();

    let mut stats = ProcessingStats::default();
    let mut is_first_chunk = true;

    if content_type == ContentType::CsvWithHeader {
        write_csv_header(&columns, &mut output)?;
    }
    if content_type == ContentType::Json {
        output.write_all(b"[\n")?;
    }

    for chunk in reader.by_ref() {
        let chunk = chunk?;

        let external = if active {
            let refs =
                reference_collector::collect_reference_strings_from_resources(&chunk.resources);
            let keys = reference_collector::collect_resource_keys_from_resources(&chunk.resources);
            resolver.resolve(refs, &keys, version).await
        } else {
            Vec::new()
        };

        let chunk_result = prepared.process_chunk_with_external(chunk, external)?;

        stats.resources_processed += chunk_result.resources_in_chunk;
        stats.output_rows += chunk_result.rows.len();
        stats.chunks_processed += 1;

        write_chunk_output(
            &chunk_result,
            content_type,
            &mut output,
            &mut is_first_chunk,
        )?;
        output.flush()?;
    }

    if content_type == ContentType::Json {
        output.write_all(b"\n]")?;
    }
    output.flush()?;

    stats.total_lines_read = reader.lines_read();
    stats.skipped_lines = reader.skipped_lines();

    Ok(stats)
}

/// Create an iterator for chunked NDJSON processing.
///
/// This is a convenience function that creates an `NdjsonChunkIterator`.
/// Use this when you want more control over how chunks are processed.
///
/// # Arguments
///
/// * `view_definition` - The ViewDefinition to execute
/// * `reader` - A buffered reader for the NDJSON input
/// * `config` - Configuration for chunk processing
///
/// # Returns
///
/// An iterator that yields `ChunkedResult` for each processed chunk.
pub fn iter_ndjson_chunks<R: BufRead>(
    view_definition: SofViewDefinition,
    reader: R,
    config: ChunkConfig,
) -> Result<NdjsonChunkIterator<R>, SofError> {
    NdjsonChunkIterator::new(view_definition, reader, config)
}

// =============================================================================
// End Streaming/Chunked Processing Types
// =============================================================================

/// Parse a JSON value into a [`helios_fhir::FhirResource`] for the given FHIR version.
///
/// Used for streaming/chunked processing where raw JSON must be converted to typed
/// resources for FHIRPath evaluation. It is the stable entry point callers use to
/// build the `external` resources passed to
/// [`PreparedViewDefinition::process_chunk_with_external`] — e.g. the compartment
/// filter, the remote-`resolve()` prefetch, and the persistence layer's
/// storage-backed `resolve()` prefetch. Wraps the private
/// [`parse_json_to_fhir_resource`].
pub fn parse_json_to_fhir_resource_pub(
    json: serde_json::Value,
    version: FhirVersion,
) -> Result<helios_fhir::FhirResource, SofError> {
    parse_json_to_fhir_resource(json, version)
}

fn parse_json_to_fhir_resource(
    json: serde_json::Value,
    version: FhirVersion,
) -> Result<helios_fhir::FhirResource, SofError> {
    match version {
        #[cfg(feature = "R4")]
        FhirVersion::R4 => {
            let resource: helios_fhir::r4::Resource =
                serde_json::from_value(json).map_err(|e| {
                    SofError::InvalidSourceContent(format!("Invalid R4 resource: {}", e))
                })?;
            Ok(helios_fhir::FhirResource::R4(Box::new(resource)))
        }
        #[cfg(feature = "R4B")]
        FhirVersion::R4B => {
            let resource: helios_fhir::r4b::Resource =
                serde_json::from_value(json).map_err(|e| {
                    SofError::InvalidSourceContent(format!("Invalid R4B resource: {}", e))
                })?;
            Ok(helios_fhir::FhirResource::R4B(Box::new(resource)))
        }
        #[cfg(feature = "R5")]
        FhirVersion::R5 => {
            let resource: helios_fhir::r5::Resource =
                serde_json::from_value(json).map_err(|e| {
                    SofError::InvalidSourceContent(format!("Invalid R5 resource: {}", e))
                })?;
            Ok(helios_fhir::FhirResource::R5(Box::new(resource)))
        }
        #[cfg(feature = "R6")]
        FhirVersion::R6 => {
            let resource: helios_fhir::r6::Resource =
                serde_json::from_value(json).map_err(|e| {
                    SofError::InvalidSourceContent(format!("Invalid R6 resource: {}", e))
                })?;
            Ok(helios_fhir::FhirResource::R6(Box::new(resource)))
        }
        // See the note in `parse_view_definition_for_version`: the variant can
        // exist without helios-sof having the matching feature enabled.
        #[allow(unreachable_patterns)]
        _ => Err(SofError::InvalidSourceContent(format!(
            "helios-sof was not compiled with support for FHIR version {:?}",
            version
        ))),
    }
}

/// Execute a ViewDefinition transformation with additional filtering options.
///
/// This function extends the basic `run_view_definition` with support for:
/// - Filtering resources by modification time (`since`)
/// - Limiting results (`limit`)
/// - Pagination (`page`)
///
/// # Arguments
///
/// * `view_definition` - The ViewDefinition to execute
/// * `bundle` - The Bundle containing resources to transform
/// * `content_type` - Desired output format
/// * `options` - Additional filtering and control options
///
/// # Returns
///
/// The transformed data in the requested format, with filtering applied.
pub fn run_view_definition_with_options(
    view_definition: SofViewDefinition,
    bundle: SofBundle,
    content_type: ContentType,
    options: RunOptions,
) -> Result<Vec<u8>, SofError> {
    // Filter bundle resources by since parameter before processing
    let filtered_bundle = if let Some(since) = options.since {
        filter_bundle_by_since(bundle, since)?
    } else {
        bundle
    };

    run_view_definition_inner(
        view_definition,
        filtered_bundle,
        content_type,
        options,
        Vec::new(),
    )
}

/// Runs a ViewDefinition with remote `resolve()` enabled.
///
/// When `config` is active, references pointing at trusted (allowlisted) servers
/// are fetched up-front and folded into the resolution pool before the
/// (synchronous) row generation runs. When inactive, this behaves exactly like
/// [`run_view_definition_with_options`]. Remote resolution applies to the
/// (non-streaming) Bundle path only.
pub async fn run_view_definition_with_options_remote(
    view_definition: SofViewDefinition,
    bundle: SofBundle,
    content_type: ContentType,
    options: RunOptions,
    config: &RemoteResolveConfig,
) -> Result<Vec<u8>, SofError> {
    let filtered_bundle = if let Some(since) = options.since {
        filter_bundle_by_since(bundle, since)?
    } else {
        bundle
    };

    let external = if config.is_active() {
        remote_fetch::prefetch_external_resources(&filtered_bundle, config).await
    } else {
        Vec::new()
    };

    run_view_definition_inner(
        view_definition,
        filtered_bundle,
        content_type,
        options,
        external,
    )
}

/// Shared tail of the run pipeline: process (with any external resources) →
/// paginate → format. The `bundle` must already be `since`-filtered.
fn run_view_definition_inner(
    view_definition: SofViewDefinition,
    bundle: SofBundle,
    content_type: ContentType,
    options: RunOptions,
    external: Vec<ExternalResource>,
) -> Result<Vec<u8>, SofError> {
    // Declared column types fix the Parquet / Arrow schema, as on the REST path.
    let declared = view_definition.try_declared_columns()?;
    // Process the ViewDefinition to generate tabular data
    let processed_result =
        process_view_definition_with_external(view_definition, bundle, external)?;

    // Apply pagination if needed
    let processed_result = if options.limit.is_some() || options.page.is_some() {
        apply_pagination_to_result(processed_result, options.limit, options.page)?
    } else {
        processed_result
    };

    // Format the result according to the requested content type
    format_output_with_schema(
        processed_result,
        content_type,
        options.parquet_options.as_ref(),
        &declared,
    )
}

pub fn process_view_definition(
    view_definition: SofViewDefinition,
    bundle: SofBundle,
) -> Result<ProcessedResult, SofError> {
    process_view_definition_with_external(view_definition, bundle, Vec::<ExternalResource>::new())
}

/// Like [`process_view_definition`], but folds `external` resources (fetched by the
/// remote `resolve()` prefetch) into the resolution pool. `external` must already
/// be parsed in the bundle's FHIR version.
pub fn process_view_definition_with_external<E: Into<ExternalResource>>(
    view_definition: SofViewDefinition,
    bundle: SofBundle,
    external: Vec<E>,
) -> Result<ProcessedResult, SofError> {
    // Ensure both resources use the same FHIR version
    if view_definition.version() != bundle.version() {
        return Err(SofError::InvalidViewDefinition(
            "ViewDefinition and Bundle must use the same FHIR version".to_string(),
        ));
    }
    let external: Vec<ExternalResource> = external.into_iter().map(Into::into).collect();

    match (view_definition, bundle) {
        #[cfg(feature = "R4")]
        (SofViewDefinition::R4(vd), SofBundle::R4(bundle)) => {
            process_view_definition_generic(vd, bundle, external)
        }
        #[cfg(feature = "R4B")]
        (SofViewDefinition::R4B(vd), SofBundle::R4B(bundle)) => {
            process_view_definition_generic(vd, bundle, external)
        }
        #[cfg(feature = "R5")]
        (SofViewDefinition::R5(vd), SofBundle::R5(bundle)) => {
            process_view_definition_generic(vd, bundle, external)
        }
        #[cfg(feature = "R6")]
        (SofViewDefinition::R6(vd), SofBundle::R6(bundle)) => {
            process_view_definition_generic(vd, bundle, external)
        }
        // This case should never happen due to the version check above,
        // but is needed for exhaustive pattern matching when multiple features are enabled
        #[cfg(any(
            all(feature = "R4", any(feature = "R4B", feature = "R5", feature = "R6")),
            all(feature = "R4B", any(feature = "R5", feature = "R6")),
            all(feature = "R5", feature = "R6")
        ))]
        _ => {
            unreachable!("Version mismatch should have been caught by the version check above")
        }
    }
}

// Generic version-agnostic constant extraction
fn extract_view_definition_constants<VD: ViewDefinitionTrait>(
    view_definition: &VD,
) -> Result<HashMap<String, EvaluationResult>, SofError> {
    let mut variables = HashMap::new();

    // `%rowIndex` is the FHIRPath environment variable tracking the 0-based position of the
    // current element during iteration. It defaults to 0 at the resource/top level (and in any
    // non-iterating scope, such as a `unionAll` branch without `forEach`). `forEach`,
    // `forEachOrNull`, and `repeat` override it per iterated element (see
    // `expand_for_each_combinations` / `expand_repeat_combinations`).
    variables.insert("%rowIndex".to_string(), EvaluationResult::integer(0));

    if let Some(constants) = view_definition.constants() {
        for constant in constants {
            let name = constant
                .name()
                .ok_or_else(|| {
                    SofError::InvalidViewDefinition("Constant name is required".to_string())
                })?
                .to_string();

            let eval_result = constant.to_evaluation_result()?;
            // Constants are referenced with % prefix in FHIRPath expressions
            variables.insert(format!("%{}", name), eval_result);
        }
    }

    Ok(variables)
}

// Generic version-agnostic ViewDefinition processing
pub(crate) fn process_view_definition_generic<VD, B>(
    view_definition: VD,
    bundle: B,
    external: Vec<ExternalResource>,
) -> Result<ProcessedResult, SofError>
where
    VD: ViewDefinitionTrait + Serialize,
    B: BundleTrait,
    B::Resource: ResourceTrait + Sync,
    VD::Select: Sync,
{
    validate_view_definition(&view_definition)?;

    // Step 1: Extract constants/variables from ViewDefinition
    let variables = extract_view_definition_constants(&view_definition)?;

    // One terminology session for the whole run, so every row and forEach/repeat
    // context shares its cache and `FHIRPATH_TERMINOLOGY_MAX_CALLS` budget (#1802).
    // It is dropped when the run returns.
    let terminology = std::sync::Arc::new(TerminologySession::default());

    // Step 2: Filter resources by type and profile
    let target_resource_type = view_definition
        .resource()
        .ok_or_else(|| SofError::InvalidViewDefinition("Resource type is required".to_string()))?;

    // Build the bundle-wide resolution scope *before* filtering by resource type.
    // `resolve()` must be able to reach any resource in the input bundle (e.g.
    // `Encounter.subject.resolve()` -> a sibling `Patient`), not just resources of
    // the ViewDefinition's target type. This is parsed once and shared (via `Arc`)
    // across every per-resource and per-iteration evaluation context below.
    // `external` contributes remotely-prefetched resources to the same pool.
    let resolution_scope = build_resolution_scope(&bundle, external);

    let filtered_resources = filter_resources(&bundle, target_resource_type)?;

    // Step 3: Apply where clauses to filter resources
    let filtered_resources = apply_where_clauses(
        filtered_resources,
        view_definition.where_clauses(),
        &variables,
        &resolution_scope,
        &terminology,
    )?;

    // Step 4: Process all select clauses to generate rows with forEach support
    let select_clauses = view_definition.select().ok_or_else(|| {
        SofError::InvalidViewDefinition("At least one select clause is required".to_string())
    })?;

    // Generate rows for each resource using the forEach-aware approach
    let (all_columns, rows) = generate_rows_from_selects(
        &filtered_resources,
        select_clauses,
        &variables,
        &resolution_scope,
        &terminology,
    )?;

    Ok(ProcessedResult {
        columns: all_columns,
        rows,
    })
}

/// Renders a lint diagnostic as `"<message> at <pointer>"` for
/// [`validate_view_definition`]'s plain-text `SofError` messages — the
/// document root's own pointer (`""`) renders as `/` rather than a blank
/// suffix.
fn at_pointer(diagnostic: &lint::Diagnostic) -> String {
    let pointer: &str = if diagnostic.pointer.is_empty() {
        "/"
    } else {
        &diagnostic.pointer
    };
    format!("{} at {}", diagnostic.message, pointer)
}

/// Generic, version-agnostic ViewDefinition validation.
///
/// Delegates structural validation to [`lint::lint_view_definition`] (#821)
/// — the same engine `$sql-run`'s handler runs against the raw request JSON
/// — so `sof-cli`, `pysof`, and any other caller of this library see
/// identical rules and messages. This re-lints a document the HTTP handler
/// may already have linted once; that's expected, not a bug: this function
/// is reached by every [`PreparedViewDefinition::new`] caller, including
/// ones that never went through that handler at all, so it has to be able
/// to catch the same problems on its own.
///
/// # Which `SofError` variant
///
/// A structural problem is reported as [`SofError::InvalidViewDefinition`],
/// **except** when every error-severity diagnostic the lint found is a
/// [`lint::DiagnosticCode::FhirPathSyntax`] one — a FHIRPath expression that
/// doesn't parse. That case reports [`SofError::FhirPathError`] instead, to
/// preserve the exception *type* `sof-cli` and `pysof` callers have always
/// been able to match on for a syntax problem (see
/// `crates/pysof/src/lib.rs`), from before this function caught it here
/// rather than only during evaluation. A document with a syntax error
/// *and* some other structural problem reports `InvalidViewDefinition`.
fn validate_view_definition<VD: ViewDefinitionTrait + Serialize>(
    view_def: &VD,
) -> Result<(), SofError> {
    let mut json = serde_json::to_value(view_def).map_err(|e| {
        SofError::InvalidViewDefinition(format!(
            "failed to serialize ViewDefinition for validation: {e}"
        ))
    })?;
    // The generated FHIR struct carries no `resourceType` field of its own —
    // it's implied by which enum variant / concrete type the caller is on,
    // not part of the struct's own JSON shape (see the
    // `validate_view_definition_lints_a_view_definition_missing_resource_type_in_its_own_serialization`
    // test) — so a plain serialization never includes it. Add it back
    // before linting, or `lint_view_definition` reports a spurious
    // `not-a-view-definition` for every otherwise-valid document.
    if let Some(object) = json.as_object_mut() {
        object.insert(
            "resourceType".to_string(),
            serde_json::Value::String("ViewDefinition".to_string()),
        );
    }

    let error_diagnostics: Vec<lint::Diagnostic> = lint::lint_view_definition(&json)
        .into_iter()
        .filter(|diagnostic| diagnostic.severity == lint::Severity::Error)
        .collect();
    if !error_diagnostics.is_empty() {
        // `sof-cli` and `pysof` distinguish failures by `SofError` *variant*
        // (see `crates/pysof/src/lib.rs`'s `RustSofError` -> `PyErr` mapping:
        // `InvalidViewDefinitionError` vs. `FhirPathError`), not just by
        // message text, and did so before #821 introduced this lint-based
        // path. A FHIRPath expression that fails to parse used to only be
        // caught much later, during evaluation, and surfaced there as
        // `FhirPathError`; catching it here instead — earlier, and located
        // by pointer — must keep reporting it under the same variant, or a
        // caller that matches on the exception type breaks. So: if every
        // error the lint found is a syntax problem, this is still a
        // `FhirPathError`. Every other structural rule the lint enforces is
        // new behavior this crate never validated before #821, and keeps
        // `InvalidViewDefinition`; a document mixing a syntax error with
        // another kind of problem reports as `InvalidViewDefinition` too —
        // "something is structurally broken" is the more general failure
        // whenever both apply.
        let all_fhirpath_syntax = error_diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code == lint::DiagnosticCode::FhirPathSyntax);

        return if all_fhirpath_syntax {
            let messages: Vec<String> = error_diagnostics
                .iter()
                .map(|diagnostic| format!("Invalid FHIRPath syntax: {}", at_pointer(diagnostic)))
                .collect();
            Err(SofError::FhirPathError(messages.join("; ")))
        } else {
            let messages: Vec<String> = error_diagnostics.iter().map(at_pointer).collect();
            Err(SofError::InvalidViewDefinition(messages.join("; ")))
        };
    }

    if let Some(selects) = json.get("select").and_then(serde_json::Value::as_array) {
        check_crossed_iterations(selects)?;
    }

    // Checks that depend on the relationship between selects — how a
    // `collection` attribute reads against an ancestor's `forEach`/
    // `forEachOrNull`/`repeat`, and whether `unionAll` branches agree on
    // column names and order — which the structural lint above deliberately
    // doesn't model (its own module docs: "structural and syntactic only").
    if let Some(selects) = view_def.select() {
        for select in selects {
            validate_select(select)?;
        }
    }

    Ok(())
}

// Generic helper - no longer needs to be version-specific
fn can_be_coerced_to_boolean(result: &EvaluationResult) -> bool {
    // Check if the result can be meaningfully used as a boolean in a where clause
    match result {
        // Boolean values are obviously OK
        EvaluationResult::Boolean(_, _, _) => true,

        // Empty is OK (evaluates to false)
        EvaluationResult::Empty => true,

        // Collections are OK - they evaluate based on whether they're empty or not
        EvaluationResult::Collection { .. } => true,

        // Other types cannot be meaningfully coerced to boolean for where clauses
        // This includes: String, Integer, Decimal, Date, DateTime, Time, Quantity, Object
        _ => false,
    }
}

// Generic select validation
fn validate_select<S: ViewDefinitionSelectTrait>(select: &S) -> Result<(), SofError> {
    validate_select_with_context(select, false)
}

fn validate_select_with_context<S: ViewDefinitionSelectTrait>(
    select: &S,
    in_foreach_context: bool,
) -> Result<(), SofError>
where
    S::Select: ViewDefinitionSelectTrait,
{
    // The `sql-expressions` invariant that a select carries at most one of
    // `forEach`/`forEachOrNull`/`repeat` is structural — `lint_view_definition`
    // already reports every violation of it (#821) — so it is not
    // re-checked here. What *is* checked below (the `collection` attribute
    // and unionAll column consistency) depends on how selects relate to
    // each other, which the lint deliberately doesn't model.

    // Determine if we're entering an iteration context at this level. `repeat`
    // counts here alongside forEach/forEachOrNull: it iterates the traversed nodes
    // one row apiece, so a column under it is single-valued for the same reason.
    let entering_foreach = select.for_each().is_some()
        || select.for_each_or_null().is_some()
        || select.repeat().is_some();
    let current_foreach_context = in_foreach_context || entering_foreach;

    // Validate collection attribute with the current forEach context
    if let Some(columns) = select.column() {
        for column in columns {
            if let Some(collection_value) = column.collection() {
                if !collection_value && !current_foreach_context {
                    return Err(SofError::InvalidViewDefinition(
                        "Column 'collection' attribute must be true when specified".to_string(),
                    ));
                }
            }
        }
    }

    // Validate unionAll column consistency
    if let Some(union_selects) = select.union_all() {
        validate_union_all_columns(union_selects)?;
    }

    // Recursively validate nested selects
    if let Some(nested_selects) = select.select() {
        for nested_select in nested_selects {
            validate_select_with_context(nested_select, current_foreach_context)?;
        }
    }

    // Validate unionAll selects with forEach context
    if let Some(union_selects) = select.union_all() {
        for union_select in union_selects {
            validate_select_with_context(union_select, current_foreach_context)?;
        }
    }

    Ok(())
}

// Generic union validation
fn validate_union_all_columns<S: ViewDefinitionSelectTrait>(
    union_selects: &[S],
) -> Result<(), SofError> {
    if union_selects.len() < 2 {
        return Ok(());
    }

    // Get column names and order from first select
    let first_select = &union_selects[0];
    let first_columns = get_column_names(first_select)?;

    // Validate all other selects have the same column names in the same order
    for (index, union_select) in union_selects.iter().enumerate().skip(1) {
        let current_columns = get_column_names(union_select)?;

        if current_columns != first_columns {
            if current_columns.len() != first_columns.len()
                || !current_columns
                    .iter()
                    .all(|name| first_columns.contains(name))
            {
                return Err(SofError::InvalidViewDefinition(format!(
                    "UnionAll branch {} has different column names than first branch",
                    index
                )));
            } else {
                return Err(SofError::InvalidViewDefinition(format!(
                    "UnionAll branch {} has columns in different order than first branch",
                    index
                )));
            }
        }
    }

    Ok(())
}

// Generic column name extraction
fn get_column_names<S: ViewDefinitionSelectTrait>(select: &S) -> Result<Vec<String>, SofError> {
    let mut column_names = Vec::new();

    // Collect direct column names
    if let Some(columns) = select.column() {
        for column in columns {
            if let Some(name) = column.name() {
                column_names.push(name.to_string());
            }
        }
    }

    // If this select has unionAll but no direct columns, get columns from first unionAll branch
    if column_names.is_empty() {
        if let Some(union_selects) = select.union_all() {
            if !union_selects.is_empty() {
                return get_column_names(&union_selects[0]);
            }
        }
    }

    Ok(column_names)
}

/// Builds the bundle-wide resolution pool that `resolve()` searches.
///
/// Every resource in the input bundle — regardless of type — is parsed into a
/// version-agnostic [`helios_fhir::FhirResource`] once and shared via `Arc`, so
/// that `Reference.resolve()` can dereference to any sibling resource in the
/// bundle (not only resources of the ViewDefinition's target type, and not only
/// `contained` children of the resource under evaluation).
///
/// The returned pool is installed on each evaluation context via
/// [`ResolutionScope::install`]. Each entry's `fullUrl` goes with it, so an
/// absolute reference equal to that `fullUrl` resolves to the entry (#3214).
///
/// `external` holds resources fetched from trusted remote servers (the remote
/// `resolve()` prefetch, [`remote_fetch::prefetch_external_resources`]); they are
/// appended *after* the bundle's own resources so that an in-bundle resource always
/// wins over a remotely-fetched copy of the same `Type/id`.
fn build_resolution_scope<B: BundleTrait>(
    bundle: &B,
    external: Vec<ExternalResource>,
) -> ResolutionScope {
    let resources: Vec<helios_fhir::FhirResource> = bundle
        .entries()
        .into_iter()
        .map(|resource| resource.to_fhir_resource())
        .collect();
    ResolutionScope::new(resources, bundle.entry_full_urls(), external)
}

/// A resource added to the `resolve()` pool of a run from outside its input,
/// such as one read from storage or fetched from a trusted server.
pub struct ExternalResource {
    /// The resource, parsed in the run's FHIR version.
    pub resource: helios_fhir::FhirResource,
    /// The absolute URL the resource was fetched from. An absolute reference
    /// reaches the resource only through this URL (#3214). `None` for a
    /// resource that only a relative `Type/id` reaches.
    pub full_url: Option<String>,
}

impl From<helios_fhir::FhirResource> for ExternalResource {
    fn from(resource: helios_fhir::FhirResource) -> Self {
        Self {
            resource,
            full_url: None,
        }
    }
}

/// The pool `resolve()` searches during a run: its resources, the absolute
/// URL each is known by (index-aligned), and the server's own base URL.
struct ResolutionScope {
    resources: std::sync::Arc<Vec<helios_fhir::FhirResource>>,
    full_urls: std::sync::Arc<Vec<Option<String>>>,
    local_base_url: Option<std::sync::Arc<str>>,
}

impl ResolutionScope {
    /// `resources` with their `full_urls` (index-aligned, possibly shorter),
    /// followed by `external`.
    fn new<E: Into<ExternalResource>>(
        mut resources: Vec<helios_fhir::FhirResource>,
        mut full_urls: Vec<Option<String>>,
        external: Vec<E>,
    ) -> Self {
        full_urls.resize(resources.len(), None);
        for external in external.into_iter().map(Into::into) {
            resources.push(external.resource);
            full_urls.push(external.full_url);
        }
        Self {
            resources: std::sync::Arc::new(resources),
            full_urls: std::sync::Arc::new(full_urls),
            local_base_url: None,
        }
    }

    /// Makes this pool the one `resolve()` searches in `context`.
    fn install(&self, context: &mut EvaluationContext) {
        context.set_resolution_scope(std::sync::Arc::clone(&self.resources));
        context.set_resolution_full_urls(std::sync::Arc::clone(&self.full_urls));
        if let Some(base_url) = &self.local_base_url {
            context.set_local_base_url(std::sync::Arc::clone(base_url));
        }
    }
}

// Generic resource filtering
fn filter_resources<'a, B: BundleTrait>(
    bundle: &'a B,
    resource_type: &str,
) -> Result<Vec<&'a B::Resource>, SofError> {
    Ok(bundle
        .entries()
        .into_iter()
        .filter(|resource| resource.resource_name() == resource_type)
        .collect())
}

// Generic where clause application
fn apply_where_clauses<'a, R, W>(
    resources: Vec<&'a R>,
    where_clauses: Option<&[W]>,
    variables: &HashMap<String, EvaluationResult>,
    resolution_scope: &ResolutionScope,
    terminology: &std::sync::Arc<TerminologySession>,
) -> Result<Vec<&'a R>, SofError>
where
    R: ResourceTrait,
    W: ViewDefinitionWhereTrait,
{
    if let Some(wheres) = where_clauses {
        let mut filtered = Vec::new();

        for resource in resources {
            run_limits::check_cancelled()?;
            let mut include_resource = true;

            // All where clauses must evaluate to true for the resource to be included
            for where_clause in wheres {
                let fhir_resource = resource.to_fhir_resource();
                let mut context = EvaluationContext::new(vec![fhir_resource]);
                // ViewDefinition paths are user-authored: report a typo'd leading identifier.
                context.set_unresolved_identifier_policy(UnresolvedIdentifierPolicy::Error);
                // Expose the whole bundle so `where` clauses can use `resolve()`.
                resolution_scope.install(&mut context);
                context.set_terminology_session(std::sync::Arc::clone(terminology));

                // Add variables to the context
                for (name, value) in variables {
                    context.set_variable_result(name, value.clone());
                }

                let path = where_clause.path().ok_or_else(|| {
                    SofError::InvalidViewDefinition("Where clause path is required".to_string())
                })?;

                match evaluate_expression(path, &context) {
                    Ok(result) => {
                        // Check if the result can be meaningfully used as a boolean
                        if !can_be_coerced_to_boolean(&result) {
                            return Err(SofError::InvalidViewDefinition(format!(
                                "Where clause path '{}' returns type '{}' which cannot be used as a boolean condition. \
                                 Where clauses must return boolean values, collections, or empty results.",
                                path,
                                result.type_name()
                            )));
                        }

                        // Check if result is truthy (non-empty and not false)
                        if !is_truthy(&result) {
                            include_resource = false;
                            break;
                        }
                    }
                    Err(e) => {
                        return Err(SofError::FhirPathError(format!(
                            "Error evaluating where clause '{}': {}",
                            path, e
                        )));
                    }
                }
            }

            if include_resource {
                filtered.push(resource);
            }
        }

        Ok(filtered)
    } else {
        Ok(resources)
    }
}

// Removed generate_rows_per_resource_r4 - replaced with new forEach-aware implementation

// Removed generate_rows_with_for_each_r4 - replaced with new forEach-aware implementation

// Helper functions for FHIRPath result processing
fn is_truthy(result: &EvaluationResult) -> bool {
    match result {
        EvaluationResult::Empty => false,
        EvaluationResult::Boolean(b, _, _) => *b,
        EvaluationResult::Collection { items, .. } => !items.is_empty(),
        _ => true, // Non-empty, non-false values are truthy
    }
}

fn fhirpath_result_to_json_value_collection(result: EvaluationResult) -> Option<serde_json::Value> {
    match result {
        EvaluationResult::Empty => Some(serde_json::Value::Array(vec![])),
        EvaluationResult::Collection { items, .. } => {
            // Always return array for collection columns, even if empty
            let values: Vec<serde_json::Value> = items
                .into_iter()
                .filter_map(fhirpath_result_to_json_value)
                .collect();
            Some(serde_json::Value::Array(values))
        }
        // For non-collection results in collection columns, wrap in array
        single_result => {
            if let Some(json_val) = fhirpath_result_to_json_value(single_result) {
                Some(serde_json::Value::Array(vec![json_val]))
            } else {
                Some(serde_json::Value::Array(vec![]))
            }
        }
    }
}

fn fhirpath_result_to_json_value(result: EvaluationResult) -> Option<serde_json::Value> {
    match result {
        EvaluationResult::Empty => None,
        EvaluationResult::Boolean(b, _, _) => Some(serde_json::Value::Bool(b)),
        EvaluationResult::Integer(i, _, _) => {
            Some(serde_json::Value::Number(serde_json::Number::from(i)))
        }
        EvaluationResult::Integer64(i, _, _) => {
            Some(serde_json::Value::Number(serde_json::Number::from(i)))
        }
        EvaluationResult::Decimal(d, _, _) => {
            // Check if this Decimal represents a whole number
            if d.fract().is_zero() {
                // Convert to integer if no fractional part
                if let Ok(i) = d.to_string().parse::<i64>() {
                    Some(serde_json::Value::Number(serde_json::Number::from(i)))
                } else {
                    // Handle very large numbers as strings
                    Some(serde_json::Value::String(d.to_string()))
                }
            } else {
                // Render the exact decimal rather than going through f64
                // (serde_json is built with `arbitrary_precision`). Trailing zeros
                // are stripped: evaluation artifacts such as `1.50` (from `3 / 2`
                // scale) or `0.95000000` (boundary functions) must compare equal
                // to the plain number in conformance output, so the source's
                // trailing zeros are not preserved.
                let text = d.normalize().to_string();
                if let Ok(num) = text.parse::<serde_json::Number>() {
                    Some(serde_json::Value::Number(num))
                } else {
                    Some(serde_json::Value::String(text))
                }
            }
        }
        EvaluationResult::String(s, _, _) => Some(serde_json::Value::String(s)),
        EvaluationResult::Date(s, _, _) => Some(serde_json::Value::String(s)),
        EvaluationResult::DateTime(s, _, _) => {
            // Remove "@" prefix from datetime strings if present
            let cleaned = s.strip_prefix("@").unwrap_or(&s);
            Some(serde_json::Value::String(cleaned.to_string()))
        }
        EvaluationResult::Time(s, _, _) => {
            // Remove "@T" prefix from time strings if present
            let cleaned = s.strip_prefix("@T").unwrap_or(&s);
            Some(serde_json::Value::String(cleaned.to_string()))
        }
        EvaluationResult::Collection { items, .. } => {
            if items.len() == 1 {
                // Single item collection - unwrap to the item itself
                fhirpath_result_to_json_value(items.into_iter().next().unwrap())
            } else if items.is_empty() {
                None
            } else {
                // Multiple items - convert to array
                let values: Vec<serde_json::Value> = items
                    .into_iter()
                    .filter_map(fhirpath_result_to_json_value)
                    .collect();
                Some(serde_json::Value::Array(values))
            }
        }
        EvaluationResult::Object { map, .. } => {
            let mut json_map = serde_json::Map::new();
            for (k, v) in map {
                if let Some(json_val) = fhirpath_result_to_json_value(v) {
                    json_map.insert(k, json_val);
                }
            }
            Some(serde_json::Value::Object(json_map))
        }
        // Handle other result types as strings
        _ => Some(serde_json::Value::String(format!("{:?}", result))),
    }
}

fn extract_iteration_items(result: EvaluationResult) -> Vec<EvaluationResult> {
    match result {
        EvaluationResult::Collection { items, .. } => items,
        EvaluationResult::Empty => Vec::new(),
        single_item => vec![single_item],
    }
}

// Generic row generation functions

fn generate_rows_from_selects<R, S>(
    resources: &[&R],
    selects: &[S],
    variables: &HashMap<String, EvaluationResult>,
    resolution_scope: &ResolutionScope,
    terminology: &std::sync::Arc<TerminologySession>,
) -> Result<(Vec<String>, Vec<ProcessedRow>), SofError>
where
    R: ResourceTrait + Sync,
    S: ViewDefinitionSelectTrait + Sync,
    S::Select: ViewDefinitionSelectTrait,
{
    let limits = run_limits::current();

    // Process resources in parallel
    let resource_results: Result<Vec<_>, _> = resources
        .par_iter()
        .map(|resource| {
            run_limits::scope(limits.clone(), || {
                run_limits::check_cancelled()?;
                // Each thread gets its own local column vector
                let mut local_columns = Vec::new();
                let resource_rows = generate_rows_for_resource(
                    *resource,
                    selects,
                    &mut local_columns,
                    variables,
                    resolution_scope,
                    terminology,
                )?;
                Ok::<(Vec<String>, Vec<ProcessedRow>), SofError>((local_columns, resource_rows))
            })
        })
        .collect();

    // Handle errors from parallel processing
    let resource_results = resource_results?;

    // Merge columns from all threads (maintaining order is important)
    let mut final_columns = Vec::new();
    let mut all_rows = Vec::new();

    for (local_columns, resource_rows) in resource_results {
        // Merge columns, avoiding duplicates
        for col in local_columns {
            if !final_columns.contains(&col) {
                final_columns.push(col);
            }
        }
        all_rows.extend(resource_rows);
    }

    Ok((final_columns, all_rows))
}

fn generate_rows_for_resource<R, S>(
    resource: &R,
    selects: &[S],
    all_columns: &mut Vec<String>,
    variables: &HashMap<String, EvaluationResult>,
    resolution_scope: &ResolutionScope,
    terminology: &std::sync::Arc<TerminologySession>,
) -> Result<Vec<ProcessedRow>, SofError>
where
    R: ResourceTrait,
    S: ViewDefinitionSelectTrait,
    S::Select: ViewDefinitionSelectTrait,
{
    let fhir_resource = resource.to_fhir_resource();
    let mut context = EvaluationContext::new(vec![fhir_resource]);
    // ViewDefinition paths are user-authored: report a typo'd leading identifier.
    context.set_unresolved_identifier_policy(UnresolvedIdentifierPolicy::Error);
    // Expose the whole bundle so column/forEach paths can use `resolve()`. `this`
    // stays the current resource, so `%resource`/root semantics are unchanged.
    resolution_scope.install(&mut context);
    context.set_terminology_session(std::sync::Arc::clone(terminology));

    // Add variables to the context
    for (name, value) in variables {
        context.set_variable_result(name, value.clone());
    }

    // Generate all possible row combinations for this resource
    let row_combinations = generate_row_combinations(&context, selects, all_columns, variables)?;

    Ok(row_combinations)
}

#[derive(Debug, Clone)]
struct RowCombination {
    values: Vec<Option<serde_json::Value>>,
}

fn generate_row_combinations<S>(
    context: &EvaluationContext,
    selects: &[S],
    all_columns: &mut Vec<String>,
    variables: &HashMap<String, EvaluationResult>,
) -> Result<Vec<ProcessedRow>, SofError>
where
    S: ViewDefinitionSelectTrait,
    S::Select: ViewDefinitionSelectTrait,
{
    // First pass: collect all column names to ensure consistent ordering
    collect_all_columns(selects, all_columns)?;

    // Second pass: generate all row combinations
    let columns: &[String] = all_columns;
    let row_combinations = run_limits::resource_scope(|| {
        let mut row_combinations = vec![RowCombination {
            values: vec![None; columns.len()],
        }];

        for select in selects {
            row_combinations =
                expand_select_combinations(context, select, &row_combinations, columns, variables)?;
        }
        Ok::<_, SofError>(row_combinations)
    })?;

    // Convert to ProcessedRow format
    Ok(row_combinations
        .into_iter()
        .map(|combo| ProcessedRow {
            values: combo.values,
        })
        .collect())
}

fn collect_all_columns<S>(selects: &[S], all_columns: &mut Vec<String>) -> Result<(), SofError>
where
    S: ViewDefinitionSelectTrait,
{
    for select in selects {
        // Add columns from this select
        if let Some(columns) = select.column() {
            for col in columns {
                if let Some(name) = col.name() {
                    if !all_columns.contains(&name.to_string()) {
                        all_columns.push(name.to_string());
                    }
                }
            }
        }

        // Recursively collect from nested selects
        if let Some(nested_selects) = select.select() {
            collect_all_columns(nested_selects, all_columns)?;
        }

        // Collect from unionAll
        if let Some(union_selects) = select.union_all() {
            collect_all_columns(union_selects, all_columns)?;
        }
    }
    Ok(())
}

fn expand_select_combinations<S>(
    context: &EvaluationContext,
    select: &S,
    existing_combinations: &[RowCombination],
    all_columns: &[String],
    variables: &HashMap<String, EvaluationResult>,
) -> Result<Vec<RowCombination>, SofError>
where
    S: ViewDefinitionSelectTrait,
    S::Select: ViewDefinitionSelectTrait,
{
    run_limits::check_cancelled()?;

    // Handle forEach and forEachOrNull
    if let Some(for_each_path) = select.for_each() {
        return expand_for_each_combinations(
            context,
            select,
            existing_combinations,
            all_columns,
            for_each_path,
            false,
            variables,
        );
    }

    if let Some(for_each_or_null_path) = select.for_each_or_null() {
        return expand_for_each_combinations(
            context,
            select,
            existing_combinations,
            all_columns,
            for_each_or_null_path,
            true,
            variables,
        );
    }

    // Handle repeat directive for recursive traversal
    if let Some(repeat_paths) = select.repeat() {
        return expand_repeat_combinations(
            context,
            select,
            existing_combinations,
            all_columns,
            &repeat_paths,
            variables,
        );
    }

    // Handle regular columns (no forEach)
    let mut new_combinations = Vec::new();

    for existing_combo in existing_combinations {
        run_limits::charge_row_combination()?;
        let mut new_combo = existing_combo.clone();

        // Add values from this select's columns
        if let Some(columns) = select.column() {
            for col in columns {
                if let Some(col_name) = col.name() {
                    if let Some(col_index) = all_columns.iter().position(|name| name == col_name) {
                        let path = col.path().ok_or_else(|| {
                            SofError::InvalidViewDefinition("Column path is required".to_string())
                        })?;

                        match evaluate_expression(path, context) {
                            Ok(result) => {
                                // Check if this column is marked as a collection
                                let is_collection = col.collection().unwrap_or(false);

                                new_combo.values[col_index] = if is_collection {
                                    fhirpath_result_to_json_value_collection(result)
                                } else {
                                    fhirpath_result_to_json_value(result)
                                };
                            }
                            Err(e) => {
                                return Err(SofError::FhirPathError(format!(
                                    "Error evaluating column '{}' with path '{}': {}",
                                    col_name, path, e
                                )));
                            }
                        }
                    }
                }
            }
        }

        new_combinations.push(new_combo);
    }

    // Handle nested selects
    if let Some(nested_selects) = select.select() {
        for nested_select in nested_selects {
            new_combinations = expand_select_combinations(
                context,
                nested_select,
                &new_combinations,
                all_columns,
                variables,
            )?;
        }
    }

    // Handle unionAll
    if let Some(union_selects) = select.union_all() {
        let mut union_combinations = Vec::new();

        // Process each unionAll select independently, using the combinations that already have
        // values from this select's columns and nested selects
        for union_select in union_selects {
            let select_combinations = expand_select_combinations(
                context,
                union_select,
                &new_combinations,
                all_columns,
                variables,
            )?;
            union_combinations.extend(select_combinations);
        }

        // unionAll replaces new_combinations with the union results
        // If no union results, this resource should be filtered out (no rows for this resource)
        new_combinations = union_combinations;
    }

    Ok(new_combinations)
}

/// Clone the variable map and set `%rowIndex` to `index` for the current iteration element.
///
/// `forEach`, `forEachOrNull`, and `repeat` each rebind `%rowIndex` to the 0-based position of
/// the element they are processing; nested selects and `unionAll` branches without their own
/// iteration inherit this value through the cloned map.
fn vars_with_row_index(
    variables: &HashMap<String, EvaluationResult>,
    index: usize,
) -> HashMap<String, EvaluationResult> {
    let mut item_vars = variables.clone();
    item_vars.insert(
        "%rowIndex".to_string(),
        EvaluationResult::integer(index as i64),
    );
    item_vars
}

fn expand_for_each_combinations<S>(
    context: &EvaluationContext,
    select: &S,
    existing_combinations: &[RowCombination],
    all_columns: &[String],
    for_each_path: &str,
    allow_null: bool,
    variables: &HashMap<String, EvaluationResult>,
) -> Result<Vec<RowCombination>, SofError>
where
    S: ViewDefinitionSelectTrait,
    S::Select: ViewDefinitionSelectTrait,
{
    // Evaluate the forEach expression to get iteration items
    let for_each_result = evaluate_expression(for_each_path, context).map_err(|e| {
        SofError::FhirPathError(format!(
            "Error evaluating forEach expression '{}': {}",
            for_each_path, e
        ))
    })?;

    let iteration_items = extract_iteration_items(for_each_result);

    if iteration_items.is_empty() {
        if allow_null {
            // forEachOrNull: generate a single null row per existing combination. Per the spec,
            // this row is evaluated against an empty element with `%rowIndex` = 0, so most columns
            // resolve to null while a `%rowIndex` column still yields 0.
            let empty_node = EvaluationResult::Object {
                map: HashMap::new(),
                type_info: None,
            };
            let item_vars = vars_with_row_index(variables, 0);
            let mut new_combinations = Vec::new();
            for existing_combo in existing_combinations {
                run_limits::charge_row_combination()?;
                let mut new_combo = existing_combo.clone();

                if let Some(columns) = select.column() {
                    for col in columns {
                        if let Some(col_name) = col.name() {
                            if let Some(col_index) =
                                all_columns.iter().position(|name| name == col_name)
                            {
                                let path = col.path().ok_or_else(|| {
                                    SofError::InvalidViewDefinition(
                                        "Column path is required".to_string(),
                                    )
                                })?;

                                let result = if path == "$this" {
                                    empty_node.clone()
                                } else {
                                    evaluate_path_on_item(path, &empty_node, &item_vars, context)?
                                };

                                let is_collection = col.collection().unwrap_or(false);
                                new_combo.values[col_index] = if is_collection {
                                    fhirpath_result_to_json_value_collection(result)
                                } else {
                                    fhirpath_result_to_json_value(result)
                                };
                            }
                        }
                    }
                }

                new_combinations.push(new_combo);
            }
            return Ok(new_combinations);
        } else {
            // forEach with empty collection: no rows
            return Ok(Vec::new());
        }
    }

    let mut new_combinations = Vec::new();

    // For each iteration item, create new combinations
    for (idx, item) in iteration_items.iter().enumerate() {
        // `%rowIndex` for this element scopes the columns evaluated below.
        let item_vars = vars_with_row_index(variables, idx);

        for existing_combo in existing_combinations {
            run_limits::charge_row_combination()?;
            let mut new_combo = existing_combo.clone();

            // Evaluate columns in the context of the iteration item
            if let Some(columns) = select.column() {
                for col in columns {
                    if let Some(col_name) = col.name() {
                        if let Some(col_index) =
                            all_columns.iter().position(|name| name == col_name)
                        {
                            let path = col.path().ok_or_else(|| {
                                SofError::InvalidViewDefinition(
                                    "Column path is required".to_string(),
                                )
                            })?;

                            // Use the iteration item directly for path evaluation
                            let result = if path == "$this" {
                                // Special case: $this refers to the current iteration item
                                item.clone()
                            } else {
                                // Evaluate the path on the iteration item
                                evaluate_path_on_item(path, item, &item_vars, context)?
                            };

                            // Check if this column is marked as a collection
                            let is_collection = col.collection().unwrap_or(false);

                            new_combo.values[col_index] = if is_collection {
                                fhirpath_result_to_json_value_collection(result)
                            } else {
                                fhirpath_result_to_json_value(result)
                            };
                        }
                    }
                }
            }

            new_combinations.push(new_combo);
        }
    }

    // Handle nested selects with the forEach context
    if let Some(nested_selects) = select.select() {
        let mut final_combinations = Vec::new();

        for (idx, item) in iteration_items.iter().enumerate() {
            // `%rowIndex` for this element scopes its own columns and any nested selects.
            let item_vars = vars_with_row_index(variables, idx);
            let item_context = create_iteration_context(item, &item_vars, context);

            // For each iteration item, we need to start with the combinations that have
            // the correct column values for this forEach scope
            for existing_combo in existing_combinations {
                run_limits::charge_row_combination()?;
                // Find the combination that corresponds to this iteration item
                // by looking at the values we set for columns in this forEach scope
                let mut base_combo = existing_combo.clone();

                // Update the base combination with column values for this iteration item
                if let Some(columns) = select.column() {
                    for col in columns {
                        if let Some(col_name) = col.name() {
                            if let Some(col_index) =
                                all_columns.iter().position(|name| name == col_name)
                            {
                                let path = col.path().ok_or_else(|| {
                                    SofError::InvalidViewDefinition(
                                        "Column path is required".to_string(),
                                    )
                                })?;

                                let result = if path == "$this" {
                                    item.clone()
                                } else {
                                    evaluate_path_on_item(path, item, &item_vars, context)?
                                };

                                // Check if this column is marked as a collection
                                let is_collection = col.collection().unwrap_or(false);

                                base_combo.values[col_index] = if is_collection {
                                    fhirpath_result_to_json_value_collection(result)
                                } else {
                                    fhirpath_result_to_json_value(result)
                                };
                            }
                        }
                    }
                }

                // Start with this base combination for nested processing
                let mut item_combinations = vec![base_combo];

                // Process nested selects
                for nested_select in nested_selects {
                    item_combinations = expand_select_combinations(
                        &item_context,
                        nested_select,
                        &item_combinations,
                        all_columns,
                        &item_vars,
                    )?;
                }

                final_combinations.extend(item_combinations);
            }
        }

        new_combinations = final_combinations;
    }

    // Handle unionAll within forEach context
    if let Some(union_selects) = select.union_all() {
        let mut union_combinations = Vec::new();

        for (idx, item) in iteration_items.iter().enumerate() {
            // `%rowIndex` for this element is inherited by every unionAll branch that does not
            // introduce its own `forEach`.
            let item_vars = vars_with_row_index(variables, idx);
            let item_context = create_iteration_context(item, &item_vars, context);

            // For each iteration item, process all unionAll selects
            for existing_combo in existing_combinations {
                run_limits::charge_row_combination()?;
                let mut base_combo = existing_combo.clone();

                // Update the base combination with column values for this iteration item
                if let Some(columns) = select.column() {
                    for col in columns {
                        if let Some(col_name) = col.name() {
                            if let Some(col_index) =
                                all_columns.iter().position(|name| name == col_name)
                            {
                                let path = col.path().ok_or_else(|| {
                                    SofError::InvalidViewDefinition(
                                        "Column path is required".to_string(),
                                    )
                                })?;

                                let result = if path == "$this" {
                                    item.clone()
                                } else {
                                    evaluate_path_on_item(path, item, &item_vars, context)?
                                };

                                // Check if this column is marked as a collection
                                let is_collection = col.collection().unwrap_or(false);

                                base_combo.values[col_index] = if is_collection {
                                    fhirpath_result_to_json_value_collection(result)
                                } else {
                                    fhirpath_result_to_json_value(result)
                                };
                            }
                        }
                    }
                }

                // Also evaluate columns from nested selects and add them to base_combo
                if let Some(nested_selects) = select.select() {
                    for nested_select in nested_selects {
                        if let Some(nested_columns) = nested_select.column() {
                            for col in nested_columns {
                                if let Some(col_name) = col.name() {
                                    if let Some(col_index) =
                                        all_columns.iter().position(|name| name == col_name)
                                    {
                                        let path = col.path().ok_or_else(|| {
                                            SofError::InvalidViewDefinition(
                                                "Column path is required".to_string(),
                                            )
                                        })?;

                                        let result = if path == "$this" {
                                            item.clone()
                                        } else {
                                            evaluate_path_on_item(path, item, &item_vars, context)?
                                        };

                                        // Check if this column is marked as a collection
                                        let is_collection = col.collection().unwrap_or(false);

                                        base_combo.values[col_index] = if is_collection {
                                            fhirpath_result_to_json_value_collection(result)
                                        } else {
                                            fhirpath_result_to_json_value(result)
                                        };
                                    }
                                }
                            }
                        }
                    }
                }

                // Process each unionAll select independently for this iteration item
                for union_select in union_selects {
                    let mut select_combinations = vec![base_combo.clone()];
                    select_combinations = expand_select_combinations(
                        &item_context,
                        union_select,
                        &select_combinations,
                        all_columns,
                        &item_vars,
                    )?;
                    union_combinations.extend(select_combinations);
                }
            }
        }

        // unionAll replaces new_combinations with the union results
        // If no union results, filter out this resource (no rows for this resource)
        new_combinations = union_combinations;
    }

    Ok(new_combinations)
}

/// Deepest `repeat` traversal accepted. JSON input nests at most 128 levels,
/// and every repeat level is at least an array and an object, so data alone
/// never goes deeper; a path that does (`$this`, `%resource`, the resource's
/// own type name) would otherwise recurse until the stack overflows.
pub const MAX_REPEAT_DEPTH: usize = 64;

/// Most nodes one `repeat` traversal may collect. Repeat paths that reach the
/// same children (or one path listed twice) visit each node once per path at
/// every level, so the list can grow exponentially with the data's depth.
pub const MAX_REPEAT_NODES: usize = 10_000;

/// Most iterations one output row may cross (#3130). Sibling `forEach`,
/// `forEachOrNull` and `repeat` clauses form a cross product, so the rows of
/// one resource grow as the product of their sizes. See
/// [`crossed_iterations`] for how a view is counted.
pub const MAX_CROSSED_ITERATIONS: usize = 8;

/// Number of iterations each output row of `selects` crosses: the
/// `forEach`, `forEachOrNull` and `repeat` clauses a row takes one element
/// from and that multiply each other's rows.
///
/// Sibling clauses add up. An iterating clause counts once, or as the
/// iterations nested in it when there are any, since those already run once
/// per element of it. That holds only for a nested clause whose paths
/// navigate from the element it is nested in: member steps, `$this`,
/// indexers, `as`/`is` and `where`, `ofType`, `extension`, `first`, `last`,
/// `tail`, `skip`, `take`, `single` and `distinct`, with no union or other
/// operator. A nested clause with any other path, such as `%resource.name` or
/// `(1 | 2)`, yields the same elements for every element of its parent, so it
/// multiplies the parent's rows and counts in addition to it (#3777). A
/// `unionAll` counts as its widest branch, because its branches add rows
/// rather than multiply them.
pub fn crossed_iterations(selects: &[serde_json::Value]) -> usize {
    CrossedIterations::of_siblings(selects.iter().map(clause_crossed_iterations)).rows
}

/// The iterations a group of clauses crosses, on its own and inside an
/// iterating clause.
#[derive(Clone, Copy)]
struct CrossedIterations {
    /// Iterations each row crosses.
    rows: usize,
    /// The count once an iterating clause encloses the group: `rows` when
    /// one of the iterations navigates from that clause's element and so
    /// stands for it, one more when none does.
    enclosed: usize,
}

impl CrossedIterations {
    fn of_siblings(siblings: impl Iterator<Item = Self>) -> Self {
        let mut rows = 0usize;
        let mut stands_for_parent = false;
        for sibling in siblings {
            rows = rows.saturating_add(sibling.rows);
            stands_for_parent |= sibling.enclosed == sibling.rows;
        }
        let enclosed = if stands_for_parent {
            rows
        } else {
            rows.saturating_add(1)
        };
        Self { rows, enclosed }
    }

    fn widest(self, other: Self) -> Self {
        Self {
            rows: self.rows.max(other.rows),
            enclosed: self.enclosed.max(other.enclosed),
        }
    }
}

fn clause_crossed_iterations(clause: &serde_json::Value) -> CrossedIterations {
    let Some(clause) = clause.as_object() else {
        return CrossedIterations::of_siblings(std::iter::empty());
    };
    let nested = clause
        .get("select")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .map(clause_crossed_iterations);
    let widest_branch = clause
        .get("unionAll")
        .and_then(serde_json::Value::as_array)
        .and_then(|branches| {
            branches
                .iter()
                .map(clause_crossed_iterations)
                .reduce(CrossedIterations::widest)
        });
    let inner = CrossedIterations::of_siblings(nested.chain(widest_branch));

    let mut iterates = false;
    let mut navigates = true;
    for key in ["forEach", "forEachOrNull", "repeat"] {
        let Some(value) = clause.get(key).filter(|value| !value.is_null()) else {
            continue;
        };
        iterates = true;
        navigates &= match value {
            serde_json::Value::String(path) => is_plain_navigation(path),
            serde_json::Value::Array(paths) => paths
                .iter()
                .all(|path| path.as_str().is_some_and(is_plain_navigation)),
            _ => false,
        };
    }
    if !iterates {
        return inner;
    }
    let rows = inner.enclosed;
    let enclosed = if navigates {
        rows
    } else {
        rows.saturating_add(1)
    };
    CrossedIterations { rows, enclosed }
}

/// Functions that return items of their focus, or extensions of them,
/// whatever their arguments are.
const NAVIGATION_FUNCTIONS: [&str; 11] = [
    "where",
    "ofType",
    "as",
    "extension",
    "first",
    "last",
    "tail",
    "skip",
    "take",
    "single",
    "distinct",
];

/// Whether an iteration path is known to navigate from the element it is
/// evaluated on. A path that does not parse is not.
fn is_plain_navigation(path: &str) -> bool {
    helios_fhirpath::parse_expression(path)
        .is_ok_and(|expression| navigates_from_focus(&expression))
}

/// Whether `expression` only steps from its focus to the focus itself or to
/// elements under it: member steps, `$this`, indexers, `as`/`is` and the
/// [`NAVIGATION_FUNCTIONS`]. Everything else is taken not to: an environment
/// variable (`%resource`, `%rootResource`, `%context` and constants all
/// ignore the focus), a literal, a union or other operator, and any other
/// function.
fn navigates_from_focus(expression: &helios_fhirpath::parser::Expression) -> bool {
    use helios_fhirpath::parser::{Expression, Term};
    match expression {
        Expression::Term(Term::Invocation(step)) => is_navigation_step(step),
        Expression::Term(Term::Parenthesized(inner)) => navigates_from_focus(inner),
        Expression::Invocation(base, step) => {
            navigates_from_focus(base) && is_navigation_step(step)
        }
        Expression::Indexer(base, _) | Expression::Type(base, _, _) => navigates_from_focus(base),
        _ => false,
    }
}

fn is_navigation_step(step: &helios_fhirpath::parser::Invocation) -> bool {
    use helios_fhirpath::parser::Invocation;
    match step {
        // The parser may hand a `%name` variable over as a member.
        Invocation::Member(name) => !name.starts_with('%'),
        Invocation::This => true,
        Invocation::Function(name, _) => NAVIGATION_FUNCTIONS.contains(&name.as_str()),
        Invocation::Index | Invocation::Total => false,
    }
}

/// Refuses `selects` with [`SofError::InvalidViewDefinition`] when its rows
/// cross more than [`MAX_CROSSED_ITERATIONS`] iterations. Every runner
/// checks this before it reads a resource: the in-process engine in
/// [`PreparedViewDefinition::new`], and the SQLite, PostgreSQL and MongoDB
/// runners when they compile the view.
pub fn check_crossed_iterations(selects: &[serde_json::Value]) -> Result<(), SofError> {
    let count = crossed_iterations(selects);
    if count > MAX_CROSSED_ITERATIONS {
        return Err(SofError::InvalidViewDefinition(format!(
            "each row of this view crosses {count} iterations, more than the limit of \
             {MAX_CROSSED_ITERATIONS}: sibling forEach, forEachOrNull and repeat clauses \
             multiply each other's rows, and so does a nested one whose path does not \
             navigate from its parent element"
        )));
    }
    Ok(())
}

/// Flatten a `repeat` recursive traversal into a pre-order list of descendant nodes.
///
/// Mirrors the reference implementation's `recursiveTraverse`: starting from `context`'s node,
/// each repeat path is evaluated, and for every resulting object child the child is appended and
/// then traversed in turn (the starting node itself is never included). Non-object results are
/// ignored, matching the reference's `typeof childNode === 'object'` guard. The resulting order is
/// what `%rowIndex` enumerates over.
///
/// A traversal deeper than [`MAX_REPEAT_DEPTH`] or longer than [`MAX_REPEAT_NODES`] is an
/// [`SofError::InvalidViewDefinition`]. Under [`RunLimits`] every collected node also counts
/// against the run's budget, and a cancelled run stops here with [`SofError::Cancelled`].
fn collect_repeat_nodes(
    context: &EvaluationContext,
    repeat_paths: &[&str],
    variables: &HashMap<String, EvaluationResult>,
    out: &mut Vec<EvaluationResult>,
) -> Result<(), SofError> {
    collect_repeat_nodes_at(context, repeat_paths, variables, out, 0)
}

fn collect_repeat_nodes_at(
    context: &EvaluationContext,
    repeat_paths: &[&str],
    variables: &HashMap<String, EvaluationResult>,
    out: &mut Vec<EvaluationResult>,
    depth: usize,
) -> Result<(), SofError> {
    if depth >= MAX_REPEAT_DEPTH {
        return Err(SofError::InvalidViewDefinition(format!(
            "repeat traversal is deeper than {MAX_REPEAT_DEPTH} levels; \
             check that its paths only descend"
        )));
    }
    for repeat_path in repeat_paths {
        let repeat_result = evaluate_expression(repeat_path, context).map_err(|e| {
            SofError::FhirPathError(format!(
                "Error evaluating repeat expression '{}': {}",
                repeat_path, e
            ))
        })?;

        for child_item in extract_iteration_items(repeat_result) {
            // Only object nodes participate in the traversal (matches the reference impl).
            if !matches!(child_item, EvaluationResult::Object { .. }) {
                continue;
            }
            if out.len() >= MAX_REPEAT_NODES {
                return Err(SofError::InvalidViewDefinition(format!(
                    "repeat traversal collected more than {MAX_REPEAT_NODES} nodes"
                )));
            }
            run_limits::charge_repeat_node()?;
            let child_context = create_iteration_context(&child_item, variables, context);
            out.push(child_item);
            collect_repeat_nodes_at(&child_context, repeat_paths, variables, out, depth + 1)?;
        }
    }
    Ok(())
}

fn expand_repeat_combinations<S>(
    context: &EvaluationContext,
    select: &S,
    existing_combinations: &[RowCombination],
    all_columns: &[String],
    repeat_paths: &[&str],
    variables: &HashMap<String, EvaluationResult>,
) -> Result<Vec<RowCombination>, SofError>
where
    S: ViewDefinitionSelectTrait,
    S::Select: ViewDefinitionSelectTrait,
{
    // The repeat directive performs recursive traversal of the elements reachable via the repeat
    // paths. We first flatten that traversal into a pre-order node list (see `collect_repeat_nodes`)
    // so that each emitted node can be assigned a monotonic `%rowIndex` matching the reference
    // implementation. The traversal is independent of `existing_combinations`, so it is collected
    // once and applied to each incoming combination.
    //
    // Note: Unlike forEach, repeat does NOT process the current level's columns
    // - it ONLY processes elements found via the repeat paths
    let mut nodes = Vec::new();
    collect_repeat_nodes(context, repeat_paths, variables, &mut nodes)?;

    let mut all_combinations = Vec::new();

    // Process each existing combination, emitting one row per traversed node (cross product).
    for existing_combo in existing_combinations {
        for (idx, node) in nodes.iter().enumerate() {
            run_limits::charge_row_combination()?;
            // Each traversed node gets its own `%rowIndex` (its position in the flattened list).
            let item_vars = vars_with_row_index(variables, idx);
            let node_context = create_iteration_context(node, &item_vars, context);

            // Create a combination for this node with the repeat level's columns
            let mut node_combo = existing_combo.clone();

            if let Some(columns) = select.column() {
                for col in columns {
                    if let Some(col_name) = col.name() {
                        if let Some(col_index) =
                            all_columns.iter().position(|name| name == col_name)
                        {
                            let path = col.path().ok_or_else(|| {
                                SofError::InvalidViewDefinition(
                                    "Column path is required".to_string(),
                                )
                            })?;

                            // Evaluate the path on the traversed node
                            let result = if path == "$this" {
                                node.clone()
                            } else {
                                evaluate_path_on_item(path, node, &item_vars, context)?
                            };

                            let is_collection = col.collection().unwrap_or(false);
                            node_combo.values[col_index] = if is_collection {
                                fhirpath_result_to_json_value_collection(result)
                            } else {
                                fhirpath_result_to_json_value(result)
                            };
                        }
                    }
                }
            }

            // Start with the node combination we just created
            let mut node_combinations = vec![node_combo];

            // Process nested selects (like forEach/forEachOrNull) in the node's context
            if let Some(nested_selects) = select.select() {
                for nested_select in nested_selects {
                    node_combinations = expand_select_combinations(
                        &node_context,
                        nested_select,
                        &node_combinations,
                        all_columns,
                        &item_vars,
                    )?;
                }
            }

            // Apply unionAll branches in the node's context
            if let Some(union_selects) = select.union_all() {
                let mut union_combinations = Vec::new();
                for combo in &node_combinations {
                    for union_select in union_selects {
                        let select_combinations = expand_select_combinations(
                            &node_context,
                            union_select,
                            std::slice::from_ref(combo),
                            all_columns,
                            &item_vars,
                        )?;
                        union_combinations.extend(select_combinations);
                    }
                }
                node_combinations = union_combinations;
            }

            // Add the processed combinations to our results
            // (these may have been filtered by forEach, which is correct)
            all_combinations.extend(node_combinations);
        }
    }

    Ok(all_combinations)
}

// Generic helper functions

fn evaluate_path_on_item(
    path: &str,
    item: &EvaluationResult,
    variables: &HashMap<String, EvaluationResult>,
    parent: &EvaluationContext,
) -> Result<EvaluationResult, SofError> {
    // Create a temporary context with the iteration item as the root resource
    let mut temp_context = match item {
        EvaluationResult::Object { .. } => {
            // Convert the iteration item to a resource-like structure for FHIRPath evaluation
            // For simplicity, we'll create a basic context where the item is available for evaluation
            let mut context = EvaluationContext::new(vec![]);
            context.set_this(item.clone());
            context
        }
        _ => EvaluationContext::new(vec![]),
    };
    // Carry the run's resolution pool and terminology session from the context the
    // item came from, so chained `resolve()` calls (e.g. `forEach: list.resolve()`
    // then a column that resolves a nested reference) can still reach sibling
    // resources, and terminology lookups share the run's cache and call budget.
    temp_context.inherit_resolution_scope(parent);
    temp_context.set_terminology_session(parent.terminology_session());

    // Add variables to the temporary context
    for (name, value) in variables {
        temp_context.set_variable_result(name, value.clone());
    }

    // Evaluate the FHIRPath expression in the context of the iteration item
    match evaluate_expression_typed(path, &temp_context) {
        Ok(result) => Ok(result),
        // A terminology error (the run-wide call cap, no server configured, a failed
        // request) fails the run as it does in top-level columns and where clauses; the
        // session spans the run, so swallowing it would null this column with no message
        // (#1847). Other errors keep the property-access fallback.
        Err(e) if e.is_terminology_error() => Err(SofError::FhirPathError(format!(
            "Error evaluating path '{}' on a forEach/repeat item: {}",
            path, e
        ))),
        Err(_) => {
            // If FHIRPath evaluation fails, try simple property access as fallback
            match item {
                EvaluationResult::Object { map, .. } => {
                    if let Some(value) = map.get(path) {
                        Ok(value.clone())
                    } else {
                        Ok(EvaluationResult::Empty)
                    }
                }
                _ => Ok(EvaluationResult::Empty),
            }
        }
    }
}

fn create_iteration_context(
    item: &EvaluationResult,
    variables: &HashMap<String, EvaluationResult>,
    parent: &EvaluationContext,
) -> EvaluationContext {
    // Create a new context with the iteration item as the root
    let mut context = EvaluationContext::new(vec![]);
    context.set_this(item.clone());
    // Keep the run's resolution pool available to nested selects/columns evaluated
    // against this iteration item, so `resolve()` still works here, and share the
    // run's terminology session so lookups use one cache and call budget.
    context.inherit_resolution_scope(parent);
    context.set_terminology_session(parent.terminology_session());

    // Preserve variables from the parent context
    for (name, value) in variables {
        context.set_variable_result(name, value.clone());
    }

    context
}

/// Filter a bundle's resources by their lastUpdated metadata, keeping those at
/// or after `since` (inclusive, like [`filter_resources_by_since`]). Entries
/// without a resource or without `meta.lastUpdated` are dropped.
fn filter_bundle_by_since(bundle: SofBundle, since: DateTime<Utc>) -> Result<SofBundle, SofError> {
    match bundle {
        #[cfg(feature = "R4")]
        SofBundle::R4(mut b) => {
            if let Some(entries) = b.entry.as_mut() {
                entries.retain(|entry| {
                    entry
                        .resource
                        .as_ref()
                        .and_then(|r| r.get_last_updated())
                        .map(|last_updated| last_updated >= since)
                        .unwrap_or(false)
                });
            }
            Ok(SofBundle::R4(b))
        }
        #[cfg(feature = "R4B")]
        SofBundle::R4B(mut b) => {
            if let Some(entries) = b.entry.as_mut() {
                entries.retain(|entry| {
                    entry
                        .resource
                        .as_ref()
                        .and_then(|r| r.get_last_updated())
                        .map(|last_updated| last_updated >= since)
                        .unwrap_or(false)
                });
            }
            Ok(SofBundle::R4B(b))
        }
        #[cfg(feature = "R5")]
        SofBundle::R5(mut b) => {
            if let Some(entries) = b.entry.as_mut() {
                entries.retain(|entry| {
                    entry
                        .resource
                        .as_ref()
                        .and_then(|r| r.get_last_updated())
                        .map(|last_updated| last_updated >= since)
                        .unwrap_or(false)
                });
            }
            Ok(SofBundle::R5(b))
        }
        #[cfg(feature = "R6")]
        SofBundle::R6(mut b) => {
            if let Some(entries) = b.entry.as_mut() {
                entries.retain(|entry| {
                    entry
                        .resource
                        .as_ref()
                        .and_then(|r| r.get_last_updated())
                        .map(|last_updated| last_updated >= since)
                        .unwrap_or(false)
                });
            }
            Ok(SofBundle::R6(b))
        }
    }
}

/// Apply pagination to processed results
fn apply_pagination_to_result(
    mut result: ProcessedResult,
    limit: Option<usize>,
    page: Option<usize>,
) -> Result<ProcessedResult, SofError> {
    if let Some(limit) = limit {
        let page_num = page.unwrap_or(1);
        if page_num == 0 {
            return Err(SofError::InvalidViewDefinition(
                "Page number must be greater than 0".to_string(),
            ));
        }

        let start_index = (page_num - 1) * limit;
        if start_index >= result.rows.len() {
            // Return empty result if page is beyond data
            result.rows.clear();
        } else {
            let end_index = std::cmp::min(start_index + limit, result.rows.len());
            result.rows = result.rows[start_index..end_index].to_vec();
        }
    }

    Ok(result)
}

/// Renders a [`ProcessedResult`] to bytes in the requested [`ContentType`].
///
/// Dispatches to [`format_csv`], [`format_json`], [`format_ndjson`], or
/// [`format_parquet`] based on `content_type`. Callers outside this crate
/// (REST handlers, pysof, sof-server) use this entry point so output shape is
/// consistent across consumers.
pub fn format_output(
    result: ProcessedResult,
    content_type: ContentType,
    parquet_options: Option<&ParquetOptions>,
) -> Result<Vec<u8>, SofError> {
    format_output_with_schema(result, content_type, parquet_options, &[])
}

/// Like [`format_output`], but Parquet and Arrow IPC columns found in
/// `declared` (see [`sqlquery::engine::declared_columns`]) take their Arrow
/// type from the declared FHIR type instead of being inferred from the data.
/// Other formats ignore `declared`.
pub fn format_output_with_schema(
    result: ProcessedResult,
    content_type: ContentType,
    parquet_options: Option<&ParquetOptions>,
    declared: &[sqlquery::engine::DeclaredColumn],
) -> Result<Vec<u8>, SofError> {
    match content_type {
        ContentType::Csv | ContentType::CsvWithHeader => {
            format_csv(result, content_type == ContentType::CsvWithHeader)
        }
        ContentType::Json => format_json(result),
        ContentType::NdJson => format_ndjson(result),
        ContentType::Parquet => format_parquet_with_schema(result, parquet_options, declared),
        ContentType::ArrowIpc => format_arrow_ipc_with_schema(result, declared),
    }
}

/// Builds a [`ProcessedResult`] from a stream of flat JSON-object rows.
///
/// Used by callers that receive rows as `serde_json::Value` (e.g. the REST
/// SoF runner streams) and want to feed them through the shared output
/// formatters. Column order is taken from the first row's key order;
/// subsequent rows fill in missing keys as `None`.
pub fn rows_to_processed_result(rows: Vec<serde_json::Value>) -> ProcessedResult {
    let columns: Vec<String> = match rows.first() {
        Some(serde_json::Value::Object(map)) => map.keys().cloned().collect(),
        _ => Vec::new(),
    };
    let processed_rows = rows
        .iter()
        .map(|row| {
            let values = columns
                .iter()
                .map(|col| match row {
                    serde_json::Value::Object(map) => map.get(col).cloned(),
                    _ => None,
                })
                .collect();
            ProcessedRow { values }
        })
        .collect();
    ProcessedResult {
        columns,
        rows: processed_rows,
    }
}

/// Neutralizes a CSV text cell that a spreadsheet would run as a formula.
///
/// A cell whose first character is `=`, `+`, `-`, `@`, TAB or CR (the OWASP
/// "CSV injection" set) gets a leading `'`, so a spreadsheet shows it as text.
/// A cell that is wholly a finite number is left alone: `-5`, `+3.5` and
/// `-1e3` are unchanged, while `-inf`, `-2+3` and `-` are prefixed.
///
/// Only JSON string values go through this; JSON numbers, booleans and nested
/// values are written as before. Quoting stays the writer's job: neutralize
/// first, then quote. [`format_csv`], the streaming chunk writer and HFS's
/// `$sql-export` view writer all apply it, so the same value is written the
/// same way on every path.
pub fn neutralize_csv_formula(cell: &str) -> std::borrow::Cow<'_, str> {
    if cell.starts_with(['=', '+', '-', '@', '\t', '\r'])
        && !cell.parse::<f64>().is_ok_and(f64::is_finite)
    {
        std::borrow::Cow::Owned(format!("'{cell}"))
    } else {
        std::borrow::Cow::Borrowed(cell)
    }
}

/// The CSV header cells for `columns`, each through [`neutralize_csv_formula`]
/// as a string cell is. Column names come from the ViewDefinition or Library
/// author, so a name such as `=HYPERLINK(...)` would otherwise reach other
/// users' spreadsheets as a formula.
pub fn csv_header_cells(columns: &[String]) -> Vec<std::borrow::Cow<'_, str>> {
    columns
        .iter()
        .map(|column| neutralize_csv_formula(column))
        .collect()
}

/// Renders one CSV cell from a row value (shared by the buffered and chunk writers).
fn csv_field(v: Option<&serde_json::Value>) -> String {
    match v {
        // A missing value is an empty cell whether the row carried
        // the key as JSON null or not at all (#1569).
        None | Some(serde_json::Value::Null) => String::new(),
        // For string values, extract the raw string instead of JSON serializing
        Some(serde_json::Value::String(s)) => neutralize_csv_formula(s).into_owned(),
        // For non-string values, use JSON serialization
        Some(val) => serde_json::to_string(val).unwrap_or_default(),
    }
}

/// Encodes a [`ProcessedResult`] as CSV bytes via the `csv` crate (RFC 4180).
///
/// String values are emitted raw (with formula-like text neutralized, see
/// [`neutralize_csv_formula`]); non-string values are JSON-serialised. The
/// underlying writer handles quoting for fields containing `,`, `"`, or
/// newlines, so callers do not need to escape.
pub fn format_csv(result: ProcessedResult, include_header: bool) -> Result<Vec<u8>, SofError> {
    let mut wtr = csv::Writer::from_writer(vec![]);

    if include_header {
        wtr.write_record(csv_header_cells(&result.columns).iter().map(|c| c.as_ref()))?;
    }

    for row in result.rows {
        let record: Vec<String> = row.values.iter().map(|v| csv_field(v.as_ref())).collect();
        wtr.write_record(&record)?;
    }

    wtr.into_inner()
        .map_err(|e| SofError::CsvWriterError(e.to_string()))
}

/// Encodes a [`ProcessedResult`] as a pretty-printed JSON array of row
/// objects. Missing column values are emitted as `null`.
pub fn format_json(result: ProcessedResult) -> Result<Vec<u8>, SofError> {
    let mut output = Vec::new();

    for row in result.rows {
        let mut row_obj = serde_json::Map::new();
        for (i, column) in result.columns.iter().enumerate() {
            let value = row
                .values
                .get(i)
                .and_then(|v| v.as_ref())
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            row_obj.insert(column.clone(), value);
        }
        output.push(serde_json::Value::Object(row_obj));
    }

    Ok(serde_json::to_vec_pretty(&output)?)
}

/// Incremental encoder for the JSON-array, CSV and `fhir` outputs of a row stream.
///
/// [`format_json`] and [`format_csv`] need the whole result in memory. This
/// encoder produces the same bytes one row at a time, so a caller holding a
/// stream of flat JSON-object rows (the REST SoF runner) can forward the body
/// in chunks instead of buffering every row. [`fhir`](RowStreamEncoder::fhir)
/// does the same for [`fhir_format::format_view_fhir_parameters`]. Feed rows with
/// [`push_row`](RowStreamEncoder::push_row), drain the encoded bytes with
/// [`take`](RowStreamEncoder::take), and close with
/// [`finish`](RowStreamEncoder::finish).
///
/// Like [`rows_to_processed_result`], the columns are the keys of the first
/// row: later rows fill missing keys with `null` (JSON) or an empty cell (CSV),
/// and keys the first row did not carry are dropped.
pub struct RowStreamEncoder {
    kind: RowStreamKind,
    columns: Option<Vec<String>>,
    rows: usize,
}

enum RowStreamKind {
    Json(Vec<u8>),
    Csv {
        header: bool,
        writer: Box<csv::Writer<SharedBuf>>,
        out: SharedBuf,
    },
    Fhir(fhir_format::FhirRowEncoder),
}

/// A byte sink whose contents the encoder can take while the `csv` writer
/// keeps its handle (`csv::Writer` does not expose its inner writer mutably).
#[derive(Clone, Default)]
struct SharedBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl SharedBuf {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<u8>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Write for SharedBuf {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.lock().extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl RowStreamEncoder {
    /// An encoder for [`ContentType::Json`], [`ContentType::Csv`] or
    /// [`ContentType::CsvWithHeader`]; `None` for every other content type.
    pub fn new(content_type: ContentType) -> Option<Self> {
        let kind = match content_type {
            ContentType::Json => RowStreamKind::Json(Vec::new()),
            ContentType::Csv | ContentType::CsvWithHeader => {
                let out = SharedBuf::default();
                RowStreamKind::Csv {
                    header: content_type == ContentType::CsvWithHeader,
                    writer: Box::new(csv::Writer::from_writer(out.clone())),
                    out,
                }
            }
            _ => return None,
        };
        Some(Self {
            kind,
            columns: None,
            rows: 0,
        })
    }

    /// An encoder for the `fhir` format: a `Parameters` resource with one
    /// `row` parameter per row, typed by the ViewDefinition's declared columns.
    /// Fails, as [`fhir_format::format_view_fhir_parameters`] does, when the
    /// declared columns are invalid.
    pub fn fhir(view_json: &serde_json::Value) -> Result<Self, SofError> {
        Ok(Self {
            kind: RowStreamKind::Fhir(fhir_format::FhirRowEncoder::new(view_json)?),
            columns: None,
            rows: 0,
        })
    }

    /// Encodes one row. The first row fixes the columns.
    pub fn push_row(&mut self, row: serde_json::Value) -> Result<(), SofError> {
        if let RowStreamKind::Fhir(encoder) = &mut self.kind {
            return encoder.push_row(&row);
        }
        let mut map = match row {
            serde_json::Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        if self.columns.is_none() {
            let columns: Vec<String> = map.keys().cloned().collect();
            if let RowStreamKind::Csv {
                header: true,
                writer,
                ..
            } = &mut self.kind
            {
                writer.write_record(csv_header_cells(&columns).iter().map(|c| c.as_ref()))?;
            }
            self.columns = Some(columns);
        }
        let columns = self.columns.as_deref().unwrap_or_default();
        match &mut self.kind {
            RowStreamKind::Json(out) => {
                let mut row_obj = serde_json::Map::new();
                for column in columns {
                    let value = map.remove(column).unwrap_or(serde_json::Value::Null);
                    row_obj.insert(column.clone(), value);
                }
                // The row sits one level inside the array, so pretty-print it
                // as the only element of one and cut the array's own lines off:
                // the indentation is then exactly what `to_vec_pretty` gives
                // the whole array.
                let element = serde_json::to_vec_pretty(&[serde_json::Value::Object(row_obj)])?;
                out.extend_from_slice(if self.rows == 0 { b"[\n" } else { b",\n" });
                out.extend_from_slice(&element[2..element.len() - 2]);
            }
            RowStreamKind::Csv { writer, .. } => {
                let record: Vec<String> = columns
                    .iter()
                    .map(|column| csv_field(map.get(column)))
                    .collect();
                writer.write_record(&record)?;
            }
            RowStreamKind::Fhir(_) => {} // encoded above
        }
        self.rows += 1;
        Ok(())
    }

    /// Hands back the bytes encoded since the last call.
    pub fn take(&mut self) -> Result<Vec<u8>, SofError> {
        match &mut self.kind {
            RowStreamKind::Json(out) => Ok(std::mem::take(out)),
            RowStreamKind::Csv { writer, out, .. } => {
                writer.flush()?;
                Ok(std::mem::take(&mut *out.lock()))
            }
            RowStreamKind::Fhir(encoder) => Ok(encoder.take()),
        }
    }

    /// Closes the output and returns the remaining bytes. A result without
    /// rows is `[]` for JSON and the (empty) header record for CSV, as in the
    /// buffered formatters.
    pub fn finish(mut self) -> Result<Vec<u8>, SofError> {
        match &mut self.kind {
            RowStreamKind::Fhir(encoder) => return Ok(encoder.finish()),
            RowStreamKind::Json(out) => {
                out.extend_from_slice(if self.rows == 0 { b"[]" } else { b"\n]" });
            }
            RowStreamKind::Csv {
                header: true,
                writer,
                ..
            } if self.columns.is_none() => writer.write_record(Vec::<String>::new())?,
            RowStreamKind::Csv { .. } => {}
        }
        self.take()
    }
}

/// Encodes a [`ProcessedResult`] as newline-delimited JSON. One row per
/// line; missing column values are emitted as `null`.
pub fn format_ndjson(result: ProcessedResult) -> Result<Vec<u8>, SofError> {
    let mut output = Vec::new();

    for row in result.rows {
        let mut row_obj = serde_json::Map::new();
        for (i, column) in result.columns.iter().enumerate() {
            let value = row
                .values
                .get(i)
                .and_then(|v| v.as_ref())
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            row_obj.insert(column.clone(), value);
        }
        let line = serde_json::to_string(&serde_json::Value::Object(row_obj))?;
        output.extend_from_slice(line.as_bytes());
        output.push(b'\n');
    }

    Ok(output)
}

/// Streams `result`'s rows to `write` as Arrow [`RecordBatch`]es of at most
/// `batch_size` rows. The shared batch builder behind every columnar output
/// (Parquet, Arrow IPC) and [`run_view_definition_record_batches`].
fn for_each_record_batch<F>(
    schema_ref: &std::sync::Arc<arrow::datatypes::Schema>,
    result: &ProcessedResult,
    batch_size: usize,
    mut write: F,
) -> Result<(), SofError>
where
    F: FnMut(arrow::record_batch::RecordBatch) -> Result<(), SofError>,
{
    use arrow::record_batch::RecordBatch;

    let mut row_offset = 0;
    while row_offset < result.rows.len() {
        let batch_end = (row_offset + batch_size).min(result.rows.len());
        let batch_rows = &result.rows[row_offset..batch_end];

        let batch_arrays =
            parquet_schema::process_to_arrow_arrays(schema_ref, &result.columns, batch_rows)?;

        let batch = RecordBatch::try_new(schema_ref.clone(), batch_arrays).map_err(|e| {
            SofError::ArrowConversionError(format!(
                "Failed to create RecordBatch for rows {}-{}: {}",
                row_offset, batch_end, e
            ))
        })?;

        write(batch)?;
        row_offset = batch_end;
    }
    Ok(())
}

/// Runs a ViewDefinition and returns the result as Arrow record batches with
/// their schema — the engine-side seam for columnar consumers (Parquet, Arrow
/// IPC, and external bindings such as pysof).
///
/// Declared column types and inference are identical to the Parquet output, so
/// every columnar representation of the same result agrees.
pub fn run_view_definition_record_batches(
    view_definition: SofViewDefinition,
    bundle: SofBundle,
) -> Result<
    (
        std::sync::Arc<arrow::datatypes::Schema>,
        Vec<arrow::record_batch::RecordBatch>,
    ),
    SofError,
> {
    let declared = view_definition.try_declared_columns()?;
    let result = process_view_definition(view_definition, bundle)?;
    let schema = parquet_schema::resolve_arrow_schema(&result.columns, &declared, &result.rows)?;
    let schema_ref = std::sync::Arc::new(schema);
    let batch_size = columnar_stream::STREAM_BATCH_ROWS;
    let mut batches = Vec::new();
    for_each_record_batch(&schema_ref, &result, batch_size, |batch| {
        batches.push(batch);
        Ok(())
    })?;
    Ok((schema_ref, batches))
}

/// Encodes a [`ProcessedResult`] as an Arrow IPC stream
/// (`application/vnd.apache.arrow.stream`).
///
/// Schema inference and type mapping match [`format_parquet`] exactly, so the
/// columnar outputs always agree. The stream carries its schema in-band, so
/// consumers (DuckDB, pyarrow, polars, pandas) ingest live query results
/// without any client-side parsing. For output that is produced while rows
/// are still arriving use [`columnar_stream::ArrowIpcStreamWriter`].
pub fn format_arrow_ipc(result: ProcessedResult) -> Result<Vec<u8>, SofError> {
    format_arrow_ipc_with_schema(result, &[])
}

fn format_arrow_ipc_with_schema(
    result: ProcessedResult,
    declared: &[sqlquery::engine::DeclaredColumn],
) -> Result<Vec<u8>, SofError> {
    let schema = std::sync::Arc::new(parquet_schema::resolve_arrow_schema(
        &result.columns,
        declared,
        &result.rows,
    )?);
    let mut writer = columnar_stream::ArrowIpcStreamWriter::new(Vec::new(), schema)?;
    writer.write_rows(&result.rows)?;
    writer.finish()
}

/// Encodes a [`ProcessedResult`] as a single Parquet file in memory.
///
/// The schema is inferred from `result.columns` and the row values (see
/// [`format_output_with_schema`] to fix it from declared column types). Type
/// mapping follows Pathling conventions (boolean→BOOLEAN, string/code/uri→UTF8,
/// integer/positiveInt/unsignedInt→INT32, integer64→INT64, decimal→FLOAT64,
/// dateTime/date→UTF8, `collection: true`→List<UTF8>); an inferred integer
/// column is widened to INT64 when a value exceeds 32 bits. Row groups are cut
/// by encoded size (`row_group_size_mb`). Use [`format_parquet_multi_file`]
/// when the output needs to be split across files by size.
pub fn format_parquet(
    result: ProcessedResult,
    options: Option<&ParquetOptions>,
) -> Result<Vec<u8>, SofError> {
    format_parquet_with_schema(result, options, &[])
}

fn format_parquet_with_schema(
    result: ProcessedResult,
    options: Option<&ParquetOptions>,
    declared: &[sqlquery::engine::DeclaredColumn],
) -> Result<Vec<u8>, SofError> {
    let schema = std::sync::Arc::new(parquet_schema::resolve_arrow_schema(
        &result.columns,
        declared,
        &result.rows,
    )?);
    let opts = options.cloned().unwrap_or_default();
    let mut writer = columnar_stream::ParquetStreamWriter::new(Vec::new(), schema, &opts)?;
    writer.write_rows(&result.rows)?;
    writer.finish()
}

/// Format Parquet data with automatic file splitting when size exceeds limit.
///
/// A file is closed once its estimated encoded size (flushed bytes plus the
/// open row group) reaches `max_file_size_bytes`, so files can overshoot the
/// limit by up to one batch plus the footer. Always returns at least one file.
pub fn format_parquet_multi_file(
    result: ProcessedResult,
    options: Option<&ParquetOptions>,
    max_file_size_bytes: usize,
) -> Result<Vec<Vec<u8>>, SofError> {
    format_parquet_multi_file_with_schema(result, options, max_file_size_bytes, &[])
}

/// [`format_parquet_multi_file`] with declared column types (see
/// [`format_output_with_schema`]).
pub fn format_parquet_multi_file_with_schema(
    result: ProcessedResult,
    options: Option<&ParquetOptions>,
    max_file_size_bytes: usize,
    declared: &[sqlquery::engine::DeclaredColumn],
) -> Result<Vec<Vec<u8>>, SofError> {
    let schema = std::sync::Arc::new(parquet_schema::resolve_arrow_schema(
        &result.columns,
        declared,
        &result.rows,
    )?);
    let opts = options.cloned().unwrap_or_default();
    let mut writer = columnar_stream::RollingParquetWriter::new(
        |_| Ok(Vec::new()),
        schema,
        &opts,
        max_file_size_bytes,
    );
    writer.write_rows(&result.rows)?;
    writer.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rows that exercise every shape the buffered formatters see: a later
    /// row missing a key, an extra key, nested values, quoting, formula-like
    /// text, non-ASCII, and a non-object row.
    fn mixed_stream_rows() -> Vec<serde_json::Value> {
        use serde_json::json;
        vec![
            json!({"id": "a1", "n": 1, "tags": ["x", "y"], "o": {"k": [1, {"z": null}], "e": {}}, "empty": []}),
            json!({"n": 2, "id": "b,2", "tags": [], "o": null}),
            json!({"id": "c\"3\"\nline", "n": -4.5, "extra": "dropped", "tags": ["é", "\u{1F600}"]}),
            json!({"id": "=SUM(A1)", "n": true, "o": {}}),
            json!("not an object"),
            json!({"id": "-", "n": 1e3, "tags": null, "empty": [[]], "o": {"a": {"b": {}}}}),
        ]
    }

    fn encode_streamed(ct: ContentType, rows: &[serde_json::Value], chunk: usize) -> Vec<u8> {
        let mut enc = RowStreamEncoder::new(ct).expect("streamable");
        let mut out = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            enc.push_row(row.clone()).unwrap();
            if chunk != 0 && (i + 1) % chunk == 0 {
                out.extend(enc.take().unwrap());
            }
        }
        out.extend(enc.finish().unwrap());
        out
    }

    #[test]
    fn row_stream_encoder_matches_the_buffered_formatters() {
        let all = mixed_stream_rows();
        for n in 0..=all.len() {
            let rows = &all[..n];
            for ct in [
                ContentType::Json,
                ContentType::Csv,
                ContentType::CsvWithHeader,
            ] {
                let buffered =
                    format_output(rows_to_processed_result(rows.to_vec()), ct, None).unwrap();
                for chunk in [0, 1, 2] {
                    assert_eq!(
                        String::from_utf8_lossy(&encode_streamed(ct, rows, chunk)),
                        String::from_utf8_lossy(&buffered),
                        "{ct:?} with {n} rows, chunk {chunk}"
                    );
                    assert_eq!(encode_streamed(ct, rows, chunk), buffered);
                }
            }
        }
    }

    #[test]
    fn row_stream_encoder_rejects_other_content_types() {
        assert!(RowStreamEncoder::new(ContentType::NdJson).is_none());
        assert!(RowStreamEncoder::new(ContentType::Parquet).is_none());
    }

    /// `compartment_reference_ids` accepts both reference forms the SoF spec
    /// allows, ignores a version suffix, drops an id-less reference, and
    /// de-duplicates — so a caller can turn the filter's references straight
    /// into a by-id fetch (#1453).
    #[test]
    fn compartment_reference_ids_normalises_and_dedups() {
        let refs = [
            "Patient/p1",
            "p2",
            "Patient/p1/_history/2",
            "p1",
            "Patient/",
            "",
        ]
        .map(str::to_string);
        assert_eq!(
            compartment_reference_ids(&refs, "Patient"),
            vec!["p1".to_string(), "p2".to_string()]
        );
    }

    /// A typed R4 ViewDefinition built from `json`, for exercising
    /// `validate_view_definition` (#821) the same way a real caller of this
    /// library — `sof-cli`, `pysof`, or `PreparedViewDefinition::new` itself
    /// — would end up with one.
    #[cfg(feature = "R4")]
    fn view_definition_from_json(json: serde_json::Value) -> helios_fhir::r4::ViewDefinition {
        serde_json::from_value(json).expect("test fixture must deserialize as a ViewDefinition")
    }

    /// Unwraps `err` as `SofError::InvalidViewDefinition`'s message, or
    /// fails the test with what it actually got.
    #[cfg(feature = "R4")]
    fn invalid_view_definition_message(err: SofError) -> String {
        match err {
            SofError::InvalidViewDefinition(message) => message,
            other => panic!("expected SofError::InvalidViewDefinition, got {other:?}"),
        }
    }

    /// Unwraps `err` as `SofError::FhirPathError`'s message, or fails the
    /// test with what it actually got.
    #[cfg(feature = "R4")]
    fn fhirpath_error_message(err: SofError) -> String {
        match err {
            SofError::FhirPathError(message) => message,
            other => panic!("expected SofError::FhirPathError, got {other:?}"),
        }
    }

    #[cfg(feature = "R4")]
    #[test]
    fn validate_view_definition_reports_missing_resource() {
        let vd = view_definition_from_json(serde_json::json!({
            "status": "active",
            "select": [{ "column": [{ "name": "id", "path": "id" }] }]
        }));
        let message = invalid_view_definition_message(
            validate_view_definition(&vd).expect_err("missing `resource` must fail"),
        );
        assert!(
            message.contains("missing required key `resource`"),
            "got: {message}"
        );
        // The document root's own pointer is empty, which the library-facing
        // message renders as `/` rather than a blank suffix.
        assert!(message.ends_with("at /"), "got: {message}");
    }

    #[cfg(feature = "R4")]
    #[test]
    fn validate_view_definition_reports_unknown_resource_type() {
        let vd = view_definition_from_json(serde_json::json!({
            "status": "active",
            "resource": "Nope",
            "select": [{ "column": [{ "name": "id", "path": "id" }] }]
        }));
        let message = invalid_view_definition_message(
            validate_view_definition(&vd).expect_err("unknown `resource` type must fail"),
        );
        assert!(
            message.contains("unknown resource type \"Nope\""),
            "got: {message}"
        );
    }

    #[cfg(feature = "R4")]
    #[test]
    fn validate_view_definition_reports_missing_select() {
        let vd = view_definition_from_json(serde_json::json!({
            "status": "active",
            "resource": "Patient"
        }));
        let message = invalid_view_definition_message(
            validate_view_definition(&vd).expect_err("missing `select` must fail"),
        );
        assert!(
            message.contains("missing required key `select`"),
            "got: {message}"
        );
    }

    #[cfg(feature = "R4")]
    #[test]
    fn validate_view_definition_reports_empty_select() {
        let vd = view_definition_from_json(serde_json::json!({
            "status": "active",
            "resource": "Patient",
            "select": []
        }));
        let message = invalid_view_definition_message(
            validate_view_definition(&vd).expect_err("empty `select` must fail"),
        );
        assert!(
            message.contains("required value must not be empty"),
            "got: {message}"
        );
    }

    #[cfg(feature = "R4")]
    #[test]
    fn validate_view_definition_reports_multiple_iteration_directives() {
        let vd = view_definition_from_json(serde_json::json!({
            "status": "active",
            "resource": "Patient",
            "select": [{
                "forEach": "name",
                "repeat": ["telecom"],
                "column": [{ "name": "id", "path": "id" }]
            }]
        }));
        let message = invalid_view_definition_message(
            validate_view_definition(&vd).expect_err("forEach + repeat together must fail"),
        );
        assert!(message.contains("at most one of"), "got: {message}");
    }

    /// A document whose only error-severity lint diagnostic is a FHIRPath
    /// syntax problem reports `SofError::FhirPathError`, not
    /// `InvalidViewDefinition` (#821) — `sof-cli` and `pysof` callers match
    /// on the exception/error *type* to tell a syntax problem apart from a
    /// structural one, exactly as they could before this function started
    /// catching syntax errors itself.
    #[cfg(feature = "R4")]
    #[test]
    fn validate_view_definition_reports_fhirpath_syntax_error_as_fhirpath_error() {
        let vd = view_definition_from_json(serde_json::json!({
            "status": "active",
            "resource": "Patient",
            "select": [{
                "column": [{ "name": "id", "path": "invalid.fhirpath.expression[invalid syntax" }]
            }]
        }));
        let message = fhirpath_error_message(
            validate_view_definition(&vd).expect_err("invalid FHIRPath syntax must fail"),
        );
        assert!(message.contains("FHIRPath"), "got: {message}");
        assert!(
            message.contains("at /select/0/column/0/path"),
            "got: {message}"
        );
    }

    /// A document mixing a FHIRPath syntax error with another structural
    /// problem reports `SofError::InvalidViewDefinition` — the more general
    /// "something is structurally broken" variant wins whenever more than
    /// one kind of error is present (#821).
    #[cfg(feature = "R4")]
    #[test]
    fn validate_view_definition_reports_invalid_view_definition_when_syntax_error_is_not_the_only_problem()
     {
        // Two independent problems: `forEach` + `repeat` together
        // (MultipleIterationDirectives) and a `path` that doesn't parse
        // (FhirPathSyntax) — both survive the typed round-trip
        // `view_definition_from_json` does (unlike an unknown JSON key,
        // which the generated struct's `Deserialize` silently drops before
        // `validate_view_definition` ever sees it).
        let vd = view_definition_from_json(serde_json::json!({
            "status": "active",
            "resource": "Patient",
            "select": [{
                "forEach": "name",
                "repeat": ["telecom"],
                "column": [{ "name": "id", "path": "invalid.fhirpath.expression[invalid syntax" }]
            }]
        }));
        let message = invalid_view_definition_message(
            validate_view_definition(&vd).expect_err("mixed errors must fail"),
        );
        assert!(message.contains("at most one of"), "got: {message}");
    }

    /// The one check `validate_view_definition` still runs itself (#821):
    /// `collection: false` depends on whether an ancestor `forEach` /
    /// `forEachOrNull` / `repeat` is in scope, which is a relationship
    /// between selects the structural lint deliberately doesn't model.
    /// Its message is unchanged by the delegation to the lint above.
    #[cfg(feature = "R4")]
    #[test]
    fn validate_view_definition_reports_collection_false_outside_foreach() {
        let vd = view_definition_from_json(serde_json::json!({
            "status": "active",
            "resource": "Patient",
            "select": [{
                "column": [{ "name": "id", "path": "id", "collection": false }]
            }]
        }));
        let message = invalid_view_definition_message(
            validate_view_definition(&vd).expect_err("collection: false outside forEach must fail"),
        );
        assert_eq!(
            message,
            "Column 'collection' attribute must be true when specified"
        );
    }

    #[cfg(feature = "R4")]
    #[test]
    fn validate_view_definition_accepts_a_valid_document() {
        let vd = view_definition_from_json(serde_json::json!({
            "status": "active",
            "resource": "Patient",
            "select": [{ "column": [{ "name": "id", "path": "id" }] }]
        }));
        assert!(validate_view_definition(&vd).is_ok());
    }

    /// A nested iteration whose path ignores the element it is nested in
    /// multiplies its parent's rows, so it counts in addition to the parent
    /// (#3777).
    #[test]
    fn crossed_iterations_counts_nested_paths_that_ignore_their_parent() {
        use serde_json::json;
        let column = json!([{ "name": "c", "path": "id" }]);
        let nest = |paths: &[&str]| {
            paths.iter().rev().fold(
                json!({ "column": column.clone() }),
                |inner, path| json!({ "forEach": path, "select": [inner] }),
            )
        };
        let cases = [
            (json!([nest(&["%resource.name"])]), 1),
            (json!([nest(&["name", "%resource.name"])]), 2),
            (json!([nest(&["name", "%rootResource.name"])]), 2),
            (json!([nest(&["name", "%context.name"])]), 2),
            (json!([nest(&["name", "(1 | 2 | 3)"])]), 2),
            (json!([nest(&["name", "given | %resource.telecom"])]), 2),
            (json!([nest(&["name", "iif(true, %resource.name)"])]), 2),
            (json!([nest(&["name", "given.select(%resource.name)"])]), 2),
            (json!([nest(&["name", "%resource.name", "given"])]), 2),
            (json!([nest(&["name", "given", "%resource.telecom"])]), 2),
            (json!([nest(&["name", "%resource.name", "(1 | 2)"])]), 3),
            (json!([nest(&["%resource.name"; 9])]), 9),
            (json!([nest(&["(1 | 2)"; 9])]), 9),
            (
                json!([{ "forEachOrNull": "name", "select": [
                    { "forEachOrNull": "%resource.telecom", "column": column.clone() }
                ] }]),
                2,
            ),
            (
                json!([{ "forEach": "name", "select": [
                    { "repeat": ["%resource.contact"], "column": column.clone() }
                ] }]),
                2,
            ),
            (
                json!([{ "forEach": "contact", "select": [
                    { "forEach": "telecom", "column": column.clone() },
                    { "forEach": "%resource.name", "column": column.clone() }
                ] }]),
                2,
            ),
            (
                json!([{ "forEach": "contact", "select": [
                    { "forEach": "%resource.telecom", "column": column.clone() },
                    { "forEach": "%resource.name", "column": column.clone() }
                ] }]),
                3,
            ),
            (
                json!([{ "forEach": "contact", "unionAll": [
                    { "forEach": "telecom", "column": column.clone() },
                    { "forEach": "%resource.name", "column": column.clone() }
                ] }]),
                2,
            ),
            (
                json!([{ "forEach": "contact", "select": [
                    { "select": [{ "forEach": "%resource.name", "column": column.clone() }] }
                ] }]),
                2,
            ),
        ];
        for (selects, expected) in cases {
            let selects = selects.as_array().expect("cases are select arrays").clone();
            assert_eq!(crossed_iterations(&selects), expected, "{selects:?}");
        }
    }

    /// Nested iterations whose paths navigate from their parent element
    /// count as one, however deep they nest (#3777).
    #[test]
    fn crossed_iterations_counts_nested_navigation_as_one() {
        use serde_json::json;
        let column = json!([{ "name": "c", "path": "id" }]);
        let paths = [
            "name",
            "name.given",
            "$this",
            "$this.name",
            "telecom.where(system='phone')",
            "name.where(use = %name_use)",
            "name.where(use = 'official').first()",
            "name.where(use = 'official' or use = 'nickname')[1]",
            "where(%resource.active)",
            "extension('http://example.org/a')",
            "extension('http://example.org/a').extension('b')",
            "ofType(Quantity)",
            "value.ofType(Quantity)",
            "value as Quantity",
            "component.where(code.coding.exists(system='http://loinc.org')).first()",
            "name[0]",
            "contained.ofType(Patient).name",
        ];
        let nested = paths.iter().rev().fold(
            json!({ "column": column.clone() }),
            |inner, path| json!({ "forEachOrNull": path, "select": [inner] }),
        );
        assert_eq!(crossed_iterations(&[nested]), 1);
        for path in paths {
            let selects = [json!({ "forEach": "contact", "select": [
                { "forEach": path, "column": column.clone() },
                { "repeat": ["item", "answer.item"], "column": column.clone() }
            ] })];
            assert_eq!(crossed_iterations(&selects), 2, "{path}");
            let selects = [json!({ "repeat": ["item"], "select": [
                { "forEach": path, "select": [
                    { "repeat": ["extension"], "column": column.clone() }
                ] }
            ] })];
            assert_eq!(crossed_iterations(&selects), 1, "{path}");
        }
    }

    /// Nine nested levels that each restart from the resource are refused
    /// like nine sibling iterations (#3777).
    #[cfg(feature = "R4")]
    #[test]
    fn validate_view_definition_refuses_nested_iterations_that_ignore_their_parent() {
        let view = |levels: usize, path: &str| {
            let select = (0..levels).fold(
                serde_json::json!({ "column": [{ "name": "family", "path": "family" }] }),
                |inner, _| serde_json::json!({ "forEach": path, "select": [inner] }),
            );
            view_definition_from_json(serde_json::json!({
                "status": "active",
                "resource": "Patient",
                "select": [select]
            }))
        };
        assert!(validate_view_definition(&view(MAX_CROSSED_ITERATIONS + 1, "name")).is_ok());
        assert!(validate_view_definition(&view(MAX_CROSSED_ITERATIONS, "%resource.name")).is_ok());
        let message = invalid_view_definition_message(
            validate_view_definition(&view(MAX_CROSSED_ITERATIONS + 1, "%resource.name"))
                .expect_err("one iteration over the limit must fail"),
        );
        assert!(
            message.contains(&format!(
                "crosses {} iterations, more than the limit of {MAX_CROSSED_ITERATIONS}",
                MAX_CROSSED_ITERATIONS + 1
            )),
            "got: {message}"
        );
    }

    /// Sibling iterations add up, nested ones count as the deepest
    /// iterations under them, and a `unionAll` as its widest branch (#3130).
    #[test]
    fn crossed_iterations_counts_siblings_not_nesting() {
        use serde_json::json;
        let column = json!([{ "name": "c", "path": "id" }]);
        let each = |path: &str| json!({ "forEach": path, "column": column.clone() });
        let cases = [
            (json!([{ "column": column.clone() }]), 0),
            (json!([each("name")]), 1),
            (json!([each("name"), each("telecom"), each("address")]), 3),
            (
                json!([{ "forEachOrNull": "contact", "select": [{ "forEach": "telecom",
                    "select": [{ "repeat": ["extension"], "column": column.clone() }] }] }]),
                1,
            ),
            (
                json!([{ "forEach": "contact", "select": [each("telecom"), each("name.given")] }]),
                2,
            ),
            (
                json!([each("name"), { "unionAll": [
                    each("telecom"),
                    { "select": [each("address"), each("identifier")] },
                    { "column": column.clone() }
                ] }]),
                3,
            ),
            (
                json!([{ "forEach": "contact", "unionAll": [
                    { "column": column.clone() },
                    { "select": [each("telecom"), each("name.given")] }
                ] }]),
                2,
            ),
        ];
        for (selects, expected) in cases {
            let selects = selects.as_array().expect("cases are select arrays").clone();
            assert_eq!(crossed_iterations(&selects), expected, "{selects:?}");
        }
    }

    /// A view whose rows cross more sibling iterations than
    /// `MAX_CROSSED_ITERATIONS` is refused before any resource is read, with
    /// a message that names the limit (#3130).
    #[cfg(feature = "R4")]
    #[test]
    fn validate_view_definition_refuses_more_crossed_iterations_than_the_limit() {
        let view = |iterations: usize| {
            let select: Vec<serde_json::Value> = (0..iterations)
                .map(|index| {
                    serde_json::json!({
                        "forEach": "name",
                        "column": [{ "name": format!("family_{index}"), "path": "family" }]
                    })
                })
                .collect();
            view_definition_from_json(serde_json::json!({
                "status": "active",
                "resource": "Patient",
                "select": select
            }))
        };
        assert!(validate_view_definition(&view(MAX_CROSSED_ITERATIONS)).is_ok());
        let message = invalid_view_definition_message(
            validate_view_definition(&view(MAX_CROSSED_ITERATIONS + 1))
                .expect_err("one iteration over the limit must fail"),
        );
        assert!(
            message.contains(&format!(
                "crosses {} iterations, more than the limit of {MAX_CROSSED_ITERATIONS}",
                MAX_CROSSED_ITERATIONS + 1
            )),
            "got: {message}"
        );
    }

    /// #821: the generated FHIR struct's own `Serialize` impl carries no
    /// `resourceType` field (it's implied by which concrete type/enum
    /// variant the caller is on, not part of the struct's own JSON shape).
    /// `validate_view_definition` must add it back before linting, or every
    /// otherwise-valid document would be rejected as `not-a-view-definition`.
    #[cfg(feature = "R4")]
    #[test]
    fn validate_view_definition_lints_a_view_definition_missing_resource_type_in_its_own_serialization()
     {
        let vd = view_definition_from_json(serde_json::json!({
            "status": "active",
            "resource": "Patient",
            "select": [{ "column": [{ "name": "id", "path": "id" }] }]
        }));

        let bare_json = serde_json::to_value(&vd).expect("struct must serialize");
        assert!(
            bare_json.get("resourceType").is_none(),
            "test assumption: the struct's own Serialize impl carries no \
             resourceType, got {bare_json}"
        );

        assert!(
            validate_view_definition(&vd).is_ok(),
            "validate_view_definition must add resourceType back before linting a valid document"
        );
    }

    /// The cutoff the `_since` tests below filter at (#1803).
    fn since_cutoff() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2024-01-01T00:00:00Z")
            .expect("valid RFC 3339")
            .with_timezone(&Utc)
    }

    /// A Patient with `id` and, when given, `meta.lastUpdated`.
    fn patient_last_updated(id: &str, last_updated: Option<&str>) -> serde_json::Value {
        match last_updated {
            Some(ts) => serde_json::json!({
                "resourceType": "Patient",
                "id": id,
                "meta": { "lastUpdated": ts }
            }),
            None => serde_json::json!({ "resourceType": "Patient", "id": id }),
        }
    }

    /// Patients straddling `since_cutoff()`: just before it, exactly at it in
    /// UTC, the same instant written with a `+05:00` offset, just after it, and
    /// two with no `meta.lastUpdated` at all.
    fn since_boundary_patients() -> Vec<serde_json::Value> {
        vec![
            patient_last_updated("before", Some("2023-12-31T23:59:59.999Z")),
            patient_last_updated("at-utc", Some("2024-01-01T00:00:00Z")),
            patient_last_updated("at-offset", Some("2024-01-01T05:00:00+05:00")),
            patient_last_updated("after", Some("2024-01-01T00:00:00.001Z")),
            patient_last_updated("no-meta", None),
            serde_json::json!({
                "resourceType": "Patient",
                "id": "no-last-updated",
                "meta": { "versionId": "1" }
            }),
        ]
    }

    /// `filter_resources_by_since` keeps a resource whose `lastUpdated` equals
    /// `since` (in any offset), like `_lastUpdated=ge` and the storage runners,
    /// and still drops older, missing and unparseable stamps (#1803).
    #[test]
    fn filter_resources_by_since_keeps_resources_at_or_after_since() {
        let mut resources = since_boundary_patients();
        resources.push(patient_last_updated("unparseable", Some("not-a-date")));

        let kept = filter_resources_by_since(resources, since_cutoff()).expect("filter succeeds");
        let ids: Vec<&str> = kept.iter().filter_map(|r| r["id"].as_str()).collect();
        assert_eq!(ids, ["at-utc", "at-offset", "after"]);
    }

    /// The typed-bundle filter behind `RunOptions.since` (used by `sof-cli` and
    /// `pysof`) is inclusive too, so a resource modified exactly at `since`
    /// reaches the view (#1803).
    #[cfg(feature = "R4")]
    #[test]
    fn run_view_definition_with_options_since_keeps_resources_at_or_after_since() {
        let vd = view_definition_from_json(serde_json::json!({
            "status": "active",
            "resource": "Patient",
            "select": [{ "column": [{ "name": "id", "path": "id" }] }]
        }));
        let bundle = create_bundle_from_resources_for_version(
            since_boundary_patients(),
            helios_fhir::FhirVersion::R4,
        )
        .expect("bundle builds");
        let options = RunOptions {
            since: Some(since_cutoff()),
            ..Default::default()
        };

        let out = run_view_definition_with_options(
            SofViewDefinition::R4(vd),
            bundle,
            ContentType::Json,
            options,
        )
        .expect("view runs");
        let rows: Vec<serde_json::Value> = serde_json::from_slice(&out).expect("JSON rows");
        let mut ids: Vec<&str> = rows.iter().filter_map(|r| r["id"].as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["after", "at-offset", "at-utc"]);
    }

    #[test]
    fn neutralize_csv_formula_prefixes_formula_text_but_not_numbers() {
        let prefixed = [
            ("=1+2", "'=1+2"),
            ("+cmd", "'+cmd"),
            ("-2+3", "'-2+3"),
            ("@SUM(A1)", "'@SUM(A1)"),
            ("\t=1", "'\t=1"),
            ("\r=1", "'\r=1"),
            ("-", "'-"),
            ("-inf", "'-inf"),
            ("-NaN", "'-NaN"),
        ];
        for (input, expected) in prefixed {
            assert_eq!(neutralize_csv_formula(input), expected, "input {input:?}");
        }
        for input in ["-5", "+3.5", "-1e3", "-0.25", "plain", "", "a=b"] {
            assert_eq!(neutralize_csv_formula(input), input, "input {input:?}");
        }
    }

    #[test]
    fn format_csv_neutralizes_formula_cells_but_not_numbers() {
        let result = ProcessedResult {
            columns: vec!["a".to_string(), "b".to_string()],
            rows: vec![
                ProcessedRow {
                    values: vec![
                        Some(serde_json::json!("=HYPERLINK(\"x\")")),
                        Some(serde_json::json!(-5)),
                    ],
                },
                ProcessedRow {
                    values: vec![Some(serde_json::json!("-5")), Some(serde_json::json!("@x"))],
                },
            ],
        };
        let csv = String::from_utf8(format_csv(result, true).unwrap()).unwrap();
        assert_eq!(csv, "a,b\n\"'=HYPERLINK(\"\"x\"\")\",-5\n-5,'@x\n");
    }

    #[test]
    fn every_csv_header_writer_neutralizes_formula_column_names() {
        let columns = vec![
            "=HYPERLINK(\"x\")".to_string(),
            "b".to_string(),
            "@c".to_string(),
        ];
        let expected = "\"'=HYPERLINK(\"\"x\"\")\",b,'@c
";

        let result = ProcessedResult {
            columns: columns.clone(),
            rows: Vec::new(),
        };
        let buffered = String::from_utf8(format_csv(result, true).unwrap()).unwrap();
        assert_eq!(buffered, expected);

        let mut streamed = Vec::new();
        write_csv_header(&columns, &mut streamed).unwrap();
        assert_eq!(String::from_utf8(streamed).unwrap(), expected);

        // The row encoder behind the streamed `$sql-run` response.
        let mut encoder = RowStreamEncoder::new(ContentType::CsvWithHeader).unwrap();
        let mut row = serde_json::Map::new();
        for column in &columns {
            row.insert(column.clone(), serde_json::Value::Null);
        }
        let row_columns: Vec<String> = row.keys().cloned().collect();
        encoder.push_row(serde_json::Value::Object(row)).unwrap();
        let encoded = String::from_utf8(encoder.finish().unwrap()).unwrap();
        let header = String::from_utf8(
            format_csv(
                ProcessedResult {
                    columns: row_columns,
                    rows: Vec::new(),
                },
                true,
            )
            .unwrap(),
        )
        .unwrap();
        assert!(header.contains("'=HYPERLINK") && header.contains("'@c"));
        assert_eq!(encoded.lines().next(), header.lines().next());
    }

    #[test]
    fn write_csv_chunk_neutralizes_formula_cells() {
        let chunk = ChunkedResult {
            columns: vec!["a".to_string(), "b".to_string()],
            rows: vec![ProcessedRow {
                values: vec![
                    Some(serde_json::json!("=1+2")),
                    Some(serde_json::json!("-5")),
                ],
            }],
            chunk_index: 0,
            is_last: true,
            resources_in_chunk: 1,
        };
        let mut out = Vec::new();
        write_csv_chunk(&chunk, &mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "'=1+2,-5\n");
    }
}

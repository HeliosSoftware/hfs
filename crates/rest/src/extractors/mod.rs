//! Axum extractors for FHIR-specific data.
//!
//! This module provides custom Axum extractors for common FHIR patterns:
//!
//! - [`TenantExtractor`] - Extract tenant context from request
//! - [`FhirVersionExtractor`] - Extract FHIR version from headers
//! - [`FhirResource`] - Extract and validate FHIR resources
//! - [`SearchParams`] - Extract and parse search parameters
//! - [`Pagination`] - Extract pagination parameters
//! - [`search_query_builder`] - Convert REST params to persistence SearchQuery

pub(crate) mod fhir_resource;
mod fhir_version;
mod pagination;
mod peer;
pub(crate) mod query_pairs;
mod search_params;
pub mod search_query_builder;
mod tenant;
mod user;

pub use fhir_resource::FhirResource;
pub use fhir_version::FhirVersionExtractor;
pub use pagination::Pagination;
pub use peer::{PeerIp, TrustedProxies};
pub(crate) use peer::{RateLimitPeer, client_addr, rate_limit_network, rate_limit_peer};
pub use search_params::SearchParams;
pub use search_query_builder::{
    GLOBAL_SEARCH_PARAMS, MAX_SEARCH_PARAMETERS, MAX_SEARCH_VALUES, build_search_query_for_version,
    build_search_query_from_pairs, check_search_request_size, drop_empty_parameters,
    unknown_search_params,
};
pub use tenant::TenantExtractor;
pub use user::UserKey;

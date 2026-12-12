//! HTTP middleware for the FHIR REST API.
//!
//! This module contains Axum middleware components:
//!
//! - [`allowed_hosts`] - Refuses requests addressed to a host the server does not answer to
//! - [`tenant`] - Tenant identification and extraction
//! - [`tenant_prefix`] - URL prefix stripping for tenant-in-URL routing
//! - [`content_type`] - Content negotiation
//! - [`conditional`] - Conditional request headers (If-Match, etc.)
//! - [`cross_origin`] - Refuses writes from another origin while authentication is off
//! - [`prefer`] - Prefer header handling
//! - [`panics`] - Answers a panicked handler with 500 and logs it with the tenant
//! - [`resource_type`] - Refuses paths whose type segment is not a resource type

pub mod allowed_hosts;
pub mod auth;
pub mod conditional;
pub mod content_type;
pub mod cross_origin;
pub mod panics;
pub mod prefer;
pub mod request_timeout;
pub mod resource_type;
pub mod tenant;
pub mod tenant_prefix;

pub use conditional::ConditionalHeaders;
pub use prefer::PreferHeader;
pub use tenant_prefix::{ExtractedTenantFromUrl, OriginalPath};

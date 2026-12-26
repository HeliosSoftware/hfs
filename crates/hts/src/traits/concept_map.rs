//! Trait definition for FHIR ConceptMap operations.
//!
//! Backends implement [`ConceptMapOperations`] to provide concept translation
//! (`$translate`) and closure table maintenance (`$closure`).
#![allow(dead_code)]

use async_trait::async_trait;
use helios_persistence::tenant::TenantContext;

use crate::error::HtsError;
use crate::types::{
    ClosureRequest, ClosureResponse, ResourceSearchQuery, TranslateRequest, TranslateResponse,
};

/// Operations on FHIR ConceptMap resources.
///
/// Backends implement this trait to provide `$translate` and `$closure`.
#[async_trait]
pub trait ConceptMapOperations: Send + Sync {
    /// Search for ConceptMap resources matching the given query parameters.
    ///
    /// Returns a list of FHIR ConceptMap JSON values. Returns an empty `Vec` when
    /// no resources match.
    async fn search(
        &self,
        ctx: &TenantContext,
        query: ResourceSearchQuery,
    ) -> Result<Vec<serde_json::Value>, HtsError>;

    /// Count the ConceptMap resources matching `query`, ignoring `_count` and
    /// `_offset`. Used for `Bundle.total` and `_summary=count`.
    async fn count(&self, ctx: &TenantContext, query: ResourceSearchQuery)
    -> Result<u64, HtsError>;

    /// Translate a code from one system to another using a ConceptMap.
    ///
    /// If `url` is provided, only that ConceptMap is consulted; otherwise all
    /// stored maps are searched.  Returns `result = false` (not an error) when
    /// no mapping exists.
    async fn translate(
        &self,
        ctx: &TenantContext,
        req: TranslateRequest,
    ) -> Result<TranslateResponse, HtsError>;

    /// Answer one call on a named closure table the backend stores:
    /// initialise it, add concepts to it, resynchronise from a version, or
    /// dispose of it (see [`ClosureRequest`]).
    ///
    /// Returns a ConceptMap, which serializes as the FHIR resource, holding
    /// the entries the call returns, each a narrower code with a code that
    /// subsumes it, and the table's version after the call.
    ///
    /// Returns [`HtsError::NotFound`] for an add or a resync on a table that
    /// was not initialised, [`HtsError::InvalidRequest`] for parameters that
    /// do not go together, and [`HtsError::TooCostly`] past a size limit.
    async fn closure(
        &self,
        ctx: &TenantContext,
        req: ClosureRequest,
    ) -> Result<ClosureResponse, HtsError>;
}

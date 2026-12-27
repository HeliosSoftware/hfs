//! Trait definition for FHIR ConceptMap operations.
//!
//! Backends implement [`ConceptMapOperations`] to provide concept translation
//! (`$translate`) and closure table maintenance (`$closure`).
#![allow(dead_code)]

use async_trait::async_trait;
use helios_persistence::tenant::TenantContext;

use crate::error::HtsError;
use crate::types::{
    ClosureRequest, ClosureResponse, MapGroupQuery, ResourceSearchQuery, StoredMap,
    StoredMapElement, TranslateRequest, TranslateResponse,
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
    /// If `url` is provided, only that ConceptMap is consulted; otherwise the
    /// stored maps that go from the concept's code system are.  Returns
    /// `result = false` (not an error) when no mapping exists, a named map
    /// that is not stored included.
    ///
    /// Implementations answer through [`crate::translate_engine::translate`],
    /// which is where the rules of the operation live; a backend supplies
    /// the two reads below.
    async fn translate(
        &self,
        ctx: &TenantContext,
        req: TranslateRequest,
    ) -> Result<TranslateResponse, HtsError>;

    /// Answer every request of `requests`, which are the codings of one
    /// `$translate` call, in order.
    ///
    /// Implementations answer through
    /// [`crate::translate_engine::translate_all`], so the codings share what
    /// was read and the budgets of the engine, which are the call's.
    async fn translate_all(
        &self,
        ctx: &TenantContext,
        requests: Vec<TranslateRequest>,
    ) -> Result<Vec<TranslateResponse>, HtsError>;

    /// Those of `urls` (value set URLs without a version) that
    /// `ValueSet/$validate-code` can resolve from what is stored: the URL of
    /// a stored value set, or the `valueSet` of a stored code system (its
    /// implicit value set of all codes). One statement.
    ///
    /// `$translate` asks this when a concept meets many maps with a scope,
    /// so that a scope whose lookup can only fail is not looked up. It has
    /// to cover every value set the backend's `validate_code` resolves
    /// from a stored row: a URL it leaves out is taken as not evaluable.
    /// The forms that need no stored row (`?fhir_vs`, the mimetypes value
    /// set) are not asked about; the engine always looks those up.
    async fn value_sets_resolvable(
        &self,
        ctx: &TenantContext,
        urls: &[String],
    ) -> Result<Vec<String>, HtsError>;

    /// The stored maps `$translate` may use for `query`, with their groups,
    /// ordered by URL: one indexed statement. A map operations refuse to use
    /// (see [`crate::modifiers`]) is left out. A map named by URL comes back
    /// with all its groups, even when it has none.
    async fn translate_maps(
        &self,
        ctx: &TenantContext,
        query: MapGroupQuery,
    ) -> Result<Vec<StoredMap>, HtsError>;

    /// The element rows for `code` in `system`, in the order the maps list
    /// them: one indexed statement, whatever the number of rows. `reverse`
    /// matches the target side instead of the source side. `map_id` limits
    /// the rows to one map.
    async fn translate_elements(
        &self,
        ctx: &TenantContext,
        system: &str,
        code: &str,
        reverse: bool,
        map_id: Option<&str>,
    ) -> Result<Vec<StoredMapElement>, HtsError>;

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

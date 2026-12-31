//! Axum route handlers for all FHIR Terminology Service operations.
//!
//! Each sub-module owns the handlers (and supporting logic) for one operation
//! family.  All handlers are generic over `B: TerminologyBackend` so the same
//! routing layer works with any storage backend.
//!
//! ## Module layout
//!
//! | Module | Endpoint(s) |
//! |--------|-------------|
//! | [`batch`] | `POST /` — FHIR batch/transaction |
//! | [`closure`] | `POST /$closure`, `POST /ConceptMap/$closure` |
//! | [`crud`] | `GET/POST/PUT/DELETE /CodeSystem`, `/ValueSet`, `/ConceptMap` |
//! | [`expand`] | `GET/POST /ValueSet/$expand` |
//! | [`format`] | Content-type negotiation and JSON→XML serialization (shared) |
//! | [`health`] | `GET /health` |
//! | [`import_bundle`] | `POST /import` |
//! | [`lookup`] | `GET/POST /CodeSystem/$lookup` |
//! | [`metadata`] | `GET /metadata` |
//! | [`params`] | FHIR Parameters parsing helpers (shared) |
//! | [`search`] | `GET /CodeSystem`, `/ValueSet`, `/ConceptMap` |
//! | [`subsumes`] | `GET/POST /CodeSystem/$subsumes` |
//! | [`translate`] | `GET/POST /ConceptMap/$translate` |
//! | [`validate_code`] | `GET/POST /CodeSystem/$validate-code`, `/ValueSet/$validate-code` |
//!
//! [`batch`]: self::batch
//! [`closure`]: self::closure
//! [`crud`]: self::crud
//! [`expand`]: self::expand
//! [`format`]: self::format
//! [`health`]: self::health
//! [`import_bundle`]: self::import_bundle
//! [`lookup`]: self::lookup
//! [`metadata`]: self::metadata
//! [`params`]: self::params
//! [`search`]: self::search
//! [`subsumes`]: self::subsumes
//! [`translate`]: self::translate
//! [`validate_code`]: self::validate_code

pub mod batch;
pub mod batch_validate;
pub mod closure;
pub mod crud;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod crud_transaction;
pub mod expand;
pub mod format;
pub mod health;
pub mod import_bundle;
mod invalid_content;
mod language_search;
pub mod lookup;
pub mod metadata;
pub mod params;
pub(crate) mod reserved_code_space;
pub mod search;
pub(crate) mod stored_expansion;
pub mod subsumes;
pub(crate) mod supplements;
pub mod translate;
pub mod validate_code;
pub(crate) mod validate_input;

/// The state a request with these parameters runs on when it supplies code
/// systems (`tx-resource` CodeSystems): one of its own, whose backend answers
/// for the supplied code systems and whose response caches no other request
/// sees. `None` for a request that supplies none: it runs on `state`, as it
/// always did.
///
/// # Errors
///
/// [`HtsError::TooCostly`](crate::error::HtsError::TooCostly) when the request
/// supplies more than [`crate::backends::supplied`] allows.
pub(crate) async fn supplied_state<B: crate::traits::TerminologyBackend>(
    state: &crate::state::AppState<B>,
    params: &[serde_json::Value],
) -> Result<
    Option<crate::state::AppState<crate::backends::supplied::Overlay<B>>>,
    crate::error::HtsError,
> {
    use crate::backends::supplied::{Overlay, Supplied};
    let Some(mut supplied) = Supplied::from_params(params)? else {
        return Ok(None);
    };
    supplied.admit(state.supplied_slots()).await?;
    Ok(Some(state.for_request(Overlay::new(
        std::sync::Arc::clone(&state.backend),
        supplied,
    ))))
}

/// Evaluates `$call` with `$st` bound to the state the request runs on:
/// [`supplied_state`] when the request supplies code systems, else `$state`.
///
/// Only for the outermost entry of an operation (an HTTP handler, an entry
/// of a batch). The `process_*` functions must not use it: they also run on
/// the state of such a request, which would nest one overlay in another.
macro_rules! on_request_state {
    ($state:expr, $params:expr, |$st:ident| $call:expr) => {
        match $crate::operations::supplied_state($state, $params).await? {
            Some(own) => {
                let $st = &own;
                $call
            }
            None => {
                let $st = $state;
                $call
            }
        }
    };
}
pub(crate) use on_request_state;

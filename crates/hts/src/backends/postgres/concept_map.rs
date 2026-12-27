//! PostgreSQL implementation of [`ConceptMapOperations`].
//!
//! `$translate` is answered by [`crate::translate_engine`], the same rules on
//! every backend; this backend supplies its two reads
//! ([`super::translate_store`]) and a response cache.

#![cfg(feature = "postgres")]

use async_trait::async_trait;
use helios_persistence::tenant::TenantContext;
use std::sync::Arc;

use crate::error::HtsError;
use crate::traits::ConceptMapOperations;
use crate::types::{
    ClosureRequest, ClosureResponse, MapGroupQuery, ResourceSearchQuery, StoredMap,
    StoredMapElement, TranslateRequest, TranslateResponse,
};

use super::code_system::build_synthetic_resource;
use super::{PG_TRANSLATE_RESPONSE_CACHE_MAX, PostgresTerminologyBackend, error_chain};

/// The `$translate` response cache key: the whole request, since every field
/// of it can change the answer.
fn translate_cache_key(req: &TranslateRequest) -> String {
    serde_json::to_string(req).unwrap_or_default()
}

#[async_trait]
impl ConceptMapOperations for PostgresTerminologyBackend {
    async fn translate(
        &self,
        ctx: &TenantContext,
        req: TranslateRequest,
    ) -> Result<TranslateResponse, HtsError> {
        // CM01/CM02 hot-path memo — bench pool entries repeat the same
        // translation tuples across 50 VUs. The answer also depends on the
        // stored value sets and code systems; any write to them clears the
        // cache (`invalidate_caches`).
        let cache_key = translate_cache_key(&req);
        if let Ok(read) = self.translate_response_cache.read() {
            if let Some(arc) = read.get(&cache_key) {
                return Ok((**arc).clone());
            }
        }

        let response = crate::translate_engine::translate(self, ctx, &req).await?;
        if let Ok(mut w) = self.translate_response_cache.write() {
            if !cache_key.is_empty()
                && crate::backends::cache_key_fits(&cache_key)
                && (w.len() < PG_TRANSLATE_RESPONSE_CACHE_MAX || w.contains_key(&cache_key))
            {
                w.insert(cache_key, Arc::new(response.clone()));
            }
        }
        Ok(response)
    }

    async fn translate_all(
        &self,
        ctx: &TenantContext,
        requests: Vec<TranslateRequest>,
    ) -> Result<Vec<TranslateResponse>, HtsError> {
        if requests.len() == 1 {
            let request = requests.into_iter().next().expect("one request");
            return Ok(vec![self.translate(ctx, request).await?]);
        }
        // The codings of one call share the engine's budgets, so what one
        // of them is answered can depend on the others: such an answer is
        // not written to the cache. A cached answer was computed alone, with
        // the whole budget, and may be used.
        let mut answers: Vec<Option<TranslateResponse>> = Vec::with_capacity(requests.len());
        if let Ok(read) = self.translate_response_cache.read() {
            for request in &requests {
                answers.push(
                    read.get(&translate_cache_key(request))
                        .map(|cached| (**cached).clone()),
                );
            }
        } else {
            answers.resize(requests.len(), None);
        }
        let pending: Vec<TranslateRequest> = requests
            .into_iter()
            .zip(&answers)
            .filter(|(_, answer)| answer.is_none())
            .map(|(request, _)| request)
            .collect();
        let mut computed = crate::translate_engine::translate_all(self, ctx, &pending)
            .await?
            .into_iter();
        Ok(answers
            .into_iter()
            .map(|answer| answer.or_else(|| computed.next()).unwrap_or_default())
            .collect())
    }

    async fn value_sets_resolvable(
        &self,
        _ctx: &TenantContext,
        urls: &[String],
    ) -> Result<Vec<String>, HtsError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        super::translate_store::value_sets_resolvable(&client, urls).await
    }

    async fn translate_maps(
        &self,
        _ctx: &TenantContext,
        query: MapGroupQuery,
    ) -> Result<Vec<StoredMap>, HtsError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        super::translate_store::maps(&client, &query).await
    }

    async fn translate_elements(
        &self,
        _ctx: &TenantContext,
        system: &str,
        code: &str,
        reverse: bool,
        map_id: Option<&str>,
    ) -> Result<Vec<StoredMapElement>, HtsError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        super::translate_store::elements(&client, system, code, reverse, map_id).await
    }

    async fn closure(
        &self,
        _ctx: &TenantContext,
        req: ClosureRequest,
    ) -> Result<ClosureResponse, HtsError> {
        let mut client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        super::closure_table::closure(&mut client, &req).await
    }

    async fn count(
        &self,
        _ctx: &TenantContext,
        query: ResourceSearchQuery,
    ) -> Result<u64, HtsError> {
        self.count_search_matches("concept_maps", query).await
    }

    /// Search ConceptMap resources by query parameters.
    ///
    /// `url`, `version`, and `status` use exact matching. `name` and `title`
    /// use normalized FHIR prefix matching by default and support `:contains`
    /// and `:exact`. Multiple populated fields are ANDed.
    async fn search(
        &self,
        _ctx: &TenantContext,
        mut query: ResourceSearchQuery,
    ) -> Result<Vec<serde_json::Value>, HtsError> {
        let string_search = crate::string_search::ResourceStringSearch::new(&query);
        if string_search.is_empty() {
            query.name = None;
            query.title = None;
        }
        let mut client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;

        if !string_search.is_empty() {
            return super::search_resources(
                &mut client,
                "concept_maps",
                "ConceptMap",
                query,
                string_search,
            )
            .await;
        }

        let limit = i64::from(query.count.unwrap_or(20));
        let offset = i64::from(query.offset.unwrap_or(0));

        let rows = client
            .query(
                "SELECT id, url, version, name, title, status, resource_json
                 FROM concept_maps
                 WHERE ($1::text IS NULL OR url = $1)
                   AND ($2::text IS NULL OR version = $2)
                   AND ($3::text IS NULL OR name = $3)
                   AND ($4::text IS NULL OR title = $4)
                   AND ($5::text IS NULL OR status = $5)
                 ORDER BY created_at
                 LIMIT $6 OFFSET $7",
                &[
                    &query.url,
                    &query.version,
                    &query.name,
                    &query.title,
                    &query.status,
                    &limit,
                    &offset,
                ],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

        let mut results = Vec::new();
        for row in rows {
            let id: String = row.get(0);
            let url: String = row.get(1);
            let version: Option<String> = row.get(2);
            let name: Option<String> = row.get(3);
            let title: Option<String> = row.get(4);
            let status: String = row.get(5);
            let resource_json: Option<serde_json::Value> = row.get(6);

            let mut resource = resource_json.unwrap_or_else(|| {
                build_synthetic_resource(
                    "ConceptMap",
                    &id,
                    &url,
                    version.as_deref(),
                    name.as_deref(),
                    title.as_deref(),
                    &status,
                )
            });
            // Ensure the resource id matches the table's authoritative id column
            // (may differ from resource_json after a URL-conflict upsert).
            if let Some(obj) = resource.as_object_mut() {
                obj.insert("id".to_string(), serde_json::Value::String(id));
            }
            results.push(resource);
        }
        Ok(results)
    }
}

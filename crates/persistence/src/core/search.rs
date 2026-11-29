//! Search provider traits.
//!
//! This module defines a hierarchy of search provider traits:
//! - [`SearchProvider`] - Basic single-type search
//! - [`MultiTypeSearchProvider`] - Search across multiple resource types
//! - [`IncludeProvider`] - Support for _include
//! - [`RevincludeProvider`] - Support for _revinclude
//! - [`TerminologySearchProvider`] - :above, :below, :in, :not-in
//! - [`TextSearchProvider`] - Full-text search (_text, _content, :text)

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use helios_fhir::FhirVersion;
use parking_lot::RwLock;

use crate::error::StorageResult;
use crate::search::{IndexValue, SearchParameterExtractor, SearchParameterRegistry};
use crate::tenant::TenantContext;
use crate::types::{
    IncludeDirective, IncludeType, Page, SearchBundle, SearchParamType, SearchParameter,
    SearchQuery, SearchValue, StoredResource,
};

use super::storage::ResourceStorage;

/// Reserved `id` of the synthetic `OperationOutcome` marker appended to
/// `included` when include/revinclude resolution was truncated by a
/// resource-count cap, so a Bundle stays bounded instead of unbounded (#1061).
///
/// The marker travels inside `Vec<StoredResource>` — the same channel
/// `resolve_includes`/`resolve_revincludes` already return — rather than as a
/// new `SearchResult` field, so it reaches every call site (including the
/// duplicated include-resolution block backends may carry for a sorted search
/// path) with no signature changes. Detected via [`is_include_truncation_marker`].
pub const INCLUDE_TRUNCATION_OUTCOME_ID: &str = "hfs-include-truncated";

/// Builds the synthetic truncation-marker resource described on
/// [`INCLUDE_TRUNCATION_OUTCOME_ID`].
///
/// `directive_label` should name the directive that was truncated (e.g.
/// `"_revinclude=Observation:subject"`) so the diagnostics text is
/// actionable; `limit` is the resource-count cap that was hit.
///
/// `remedy` names what the operator can actually do about it, and is supplied
/// by the caller because the cap has more than one source: a backend's own
/// configurable limit, or the fixed [`MAX_ITERATE_INCLUDED`] bound on the
/// `:iterate` continuation, which applies to every backend. Naming one
/// backend's environment variable here would misdirect callers of the other
/// path.
pub fn include_truncation_outcome(
    tenant: &TenantContext,
    fhir_version: FhirVersion,
    limit: usize,
    directive_label: &str,
    remedy: &str,
) -> StoredResource {
    let now = chrono::Utc::now();
    let content = serde_json::json!({
        "resourceType": "OperationOutcome",
        "issue": [{
            "severity": "warning",
            "code": "incomplete",
            "diagnostics": format!(
                "included resources for '{directive_label}' were truncated at {limit} \
                 resources; {remedy}"
            ),
        }]
    });
    StoredResource::from_storage(
        "OperationOutcome".to_string(),
        INCLUDE_TRUNCATION_OUTCOME_ID.to_string(),
        "1".to_string(),
        tenant.tenant_id().clone(),
        content,
        now,
        now,
        None,
        fhir_version,
    )
}

/// True when `resource` is the synthetic truncation marker built by
/// [`include_truncation_outcome`] rather than a genuine included resource.
pub fn is_include_truncation_marker(resource: &StoredResource) -> bool {
    resource.resource_type() == "OperationOutcome" && resource.id() == INCLUDE_TRUNCATION_OUTCOME_ID
}

/// Result of a search operation.
#[derive(Debug, Clone)]
pub struct SearchResult {
    /// The matching resources.
    pub resources: Page<StoredResource>,

    /// Included resources (from _include/_revinclude).
    pub included: Vec<StoredResource>,

    /// Total count of matches (if requested via _total).
    pub total: Option<u64>,

    /// Relevance scores (`Bundle.entry.search.score`) for matched resources,
    /// keyed by resource URL (`Type/id`). Populated by backends that compute
    /// relevance (e.g. Elasticsearch full-text search); empty otherwise.
    pub scores: HashMap<String, f64>,
}

impl SearchResult {
    /// Creates a new search result.
    pub fn new(resources: Page<StoredResource>) -> Self {
        Self {
            resources,
            included: Vec::new(),
            total: None,
            scores: HashMap::new(),
        }
    }

    /// Adds included resources.
    pub fn with_included(mut self, included: Vec<StoredResource>) -> Self {
        self.included = included;
        self
    }

    /// Sets the total count.
    pub fn with_total(mut self, total: u64) -> Self {
        self.total = Some(total);
        self
    }

    /// Sets the relevance scores, keyed by resource URL (`Type/id`).
    pub fn with_scores(mut self, scores: HashMap<String, f64>) -> Self {
        self.scores = scores;
        self
    }

    /// Returns the number of matching resources in this page.
    pub fn len(&self) -> usize {
        self.resources.len()
    }

    /// Returns true if there are no matching resources.
    pub fn is_empty(&self) -> bool {
        self.resources.is_empty()
    }

    /// Returns the cursor for the next page, if there is one.
    pub fn next_cursor(&self) -> Option<&String> {
        self.resources.page_info.next_cursor.as_ref()
    }

    /// Returns the cursor for the previous page, if there is one.
    pub fn previous_cursor(&self) -> Option<&String> {
        self.resources.page_info.previous_cursor.as_ref()
    }

    /// Returns whether there are more results after this page.
    pub fn has_next(&self) -> bool {
        self.resources.page_info.has_next
    }

    /// Returns whether there are results before this page.
    pub fn has_previous(&self) -> bool {
        self.resources.page_info.has_previous
    }

    /// Converts the result to a FHIR SearchBundle, copying each resource.
    ///
    /// Prefer [`Self::into_bundle`] on a request path: the copy here is a deep
    /// clone of every matched resource's JSON, and a handler that is about to
    /// drop the `SearchResult` has no use for it.
    pub fn to_bundle(&self, base_url: &str, self_link: &str) -> SearchBundle {
        self.to_bundle_with_page_size(base_url, self_link, None)
    }

    /// [`Self::to_bundle`] for a caller that knows the page size the search
    /// ran with. Offset-paged `previous` links step back by it; without it they
    /// use the request's `_count`, and are left out when that is absent too.
    pub fn to_bundle_with_page_size(
        &self,
        base_url: &str,
        self_link: &str,
        page_size: Option<usize>,
    ) -> SearchBundle {
        use crate::types::BundleEntry;

        let mut bundle = self.bundle_shell(self_link, page_size);

        for resource in &self.resources.items {
            let url = resource.url();
            let score = self.scores.get(&url).copied();
            bundle = bundle.with_entry(
                BundleEntry::match_entry(
                    format!("{}/{}", base_url, url),
                    resource.content_with_meta(),
                )
                .with_score(score),
            );
        }

        for resource in &self.included {
            bundle = bundle.with_entry(if is_include_truncation_marker(resource) {
                // Defensive fallback for callers that build a bundle straight
                // from `included` without draining truncation markers first
                // (the REST search handler does drain them, routing the
                // diagnostics through its own post-subsetting warning path
                // instead — see `execute_search_bundle`).
                BundleEntry::outcome_entry(resource.content().clone())
            } else {
                BundleEntry::include_entry(
                    format!("{}/{}", base_url, resource.url()),
                    resource.content_with_meta(),
                )
            });
        }

        bundle
    }

    /// Converts the result to a FHIR SearchBundle, moving each resource's JSON
    /// into its entry.
    ///
    /// This is [`Self::to_bundle`] without the copy. `StoredResource::content`
    /// is a whole `serde_json::Value` tree — for a 20-row page of Synthea
    /// Observations that clone measured 3.7 µs per resource, 73 µs per page,
    /// and it bought nothing: every request handler drops the `SearchResult`
    /// immediately afterwards.
    pub fn into_bundle(self, base_url: &str, self_link: &str) -> SearchBundle {
        self.into_bundle_with_page_size(base_url, self_link, None)
    }

    /// [`Self::into_bundle`] with the page size the search ran with; see
    /// [`Self::to_bundle_with_page_size`].
    pub fn into_bundle_with_page_size(
        self,
        base_url: &str,
        self_link: &str,
        page_size: Option<usize>,
    ) -> SearchBundle {
        use crate::types::BundleEntry;

        let mut bundle = self.bundle_shell(self_link, page_size);

        let SearchResult {
            resources,
            included,
            scores,
            ..
        } = self;

        for resource in resources.items {
            let url = resource.url();
            let score = scores.get(&url).copied();
            bundle = bundle.with_entry(
                BundleEntry::match_entry(
                    format!("{}/{}", base_url, url),
                    resource.into_content_with_meta(),
                )
                .with_score(score),
            );
        }

        for resource in included {
            if is_include_truncation_marker(&resource) {
                // See the matching comment in `to_bundle`.
                bundle = bundle.with_entry(BundleEntry::outcome_entry(resource.into_content()));
                continue;
            }
            let url = resource.url();
            bundle = bundle.with_entry(BundleEntry::include_entry(
                format!("{}/{}", base_url, url),
                resource.into_content_with_meta(),
            ));
        }

        bundle
    }

    /// Builds the bundle envelope — `total` and the `self` / `next` /
    /// `previous` / `first` links — shared by [`Self::to_bundle_with_page_size`]
    /// and [`Self::into_bundle_with_page_size`].
    fn bundle_shell(&self, self_link: &str, page_size: Option<usize>) -> SearchBundle {
        let mut bundle = SearchBundle::new().with_self_link(self_link);

        if let Some(total) = self.total {
            bundle = bundle.with_total(total);
        }

        // Add next link if there's more data. The self_link already contains
        // the request's query string (potentially including a `_cursor` param
        // from the previous page), so we strip any existing `_cursor=` and
        // append the new one with the correct delimiter.
        if let Some(ref cursor) = self.resources.page_info.next_cursor {
            bundle = bundle.with_next_link(replace_cursor_param(self_link, cursor));
        }

        if let Some(ref cursor) = self.resources.page_info.previous_cursor {
            bundle = bundle.with_previous_link(replace_cursor_param(self_link, cursor));
        }

        let page_info = &self.resources.page_info;
        let page_size = page_size.map(|size| size as u64).or_else(|| {
            query_param(self_link, "_count").and_then(|value| value.parse::<u64>().ok())
        });
        // A cursor request remains cursor-paged even if its final page has no
        // outgoing cursor. Only offset-paged results need this fallback.
        let offset_paged = page_info.next_cursor.is_none()
            && page_info.previous_cursor.is_none()
            && query_param(self_link, "_cursor").is_none()
            && page_size != Some(0);
        if offset_paged {
            let offset = query_param(self_link, "_offset")
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0);
            if page_info.has_next {
                let next_offset = offset.saturating_add(self.resources.items.len() as u64);
                // Empty pages and saturated offsets cannot advance the search.
                if next_offset > offset {
                    bundle = bundle.with_next_link(replace_offset_param(self_link, next_offset));
                }
            }
            // A short final page still goes back by the page size the search
            // ran with, not by the number of matches remaining on that page.
            if page_info.has_previous
                && let Some(page_size) = page_size
            {
                bundle = bundle.with_previous_link(replace_offset_param(
                    self_link,
                    offset.saturating_sub(page_size),
                ));
            }
        }

        // First-page link: the self URL with paging params (`_cursor` / `_offset`)
        // stripped. Emitted only for multi-page results (when a next/previous page
        // exists). A `last` link is intentionally not emitted: under keyset
        // (cursor) paging the final page is not cheaply computable.
        if page_info.next_cursor.is_some()
            || page_info.previous_cursor.is_some()
            || (offset_paged && (page_info.has_next || page_info.has_previous))
        {
            bundle = bundle.with_link("first", strip_paging_params(self_link));
        }

        bundle
    }
}

/// Reads the last occurrence, matching the REST search parameter extractor.
fn query_param<'a>(url: &'a str, name: &str) -> Option<std::borrow::Cow<'a, str>> {
    form_urlencoded::parse(url.split_once('?')?.1.as_bytes())
        .filter_map(|(key, value)| (key == name).then_some(value))
        .last()
}

fn replace_offset_param(url: &str, offset: u64) -> String {
    let base = strip_paging_params(url);
    let sep = if base.contains('?') { '&' } else { '?' };
    format!("{base}{sep}_offset={offset}")
}

/// Returns `url` with any `_cursor=…` and `_offset=…` query parameters removed,
/// yielding the first-page URL for a paginated search.
fn strip_paging_params(url: &str) -> String {
    let (base, query) = match url.find('?') {
        Some(pos) => (&url[..pos], &url[pos + 1..]),
        None => return url.to_string(),
    };

    let parts: Vec<String> = query
        .split('&')
        .filter(|part| {
            !part.is_empty()
                && !form_urlencoded::parse(part.as_bytes())
                    .any(|(key, _)| key == "_cursor" || key == "_offset")
        })
        .map(str::to_string)
        .collect();

    if parts.is_empty() {
        base.to_string()
    } else {
        format!("{}?{}", base, parts.join("&"))
    }
}

/// Returns `url` with any existing `_cursor=…` and `_offset=…` query parameters
/// removed and the supplied opaque `cursor` value appended as `_cursor=…`. Used
/// to build `next`/`previous` pagination links from the request's self URL.
///
/// `_offset` and `_cursor` are mutually exclusive pagination modes: a link that
/// carries both is misleading (backends give the cursor precedence, but a
/// backend that honoured `_offset` too would skip rows), so any inherited
/// `_offset` is dropped before the new cursor is added. This reuses
/// [`strip_paging_params`] to keep the two functions' notion of "paging
/// parameters" in sync.
///
/// Cursors are base64-url-safe so they don't need percent-encoding; the only
/// surgery required is stripping the old paging parameters and re-joining with
/// `&` (or `?` if the base URL has no remaining query parameters). This is
/// what makes the difference between
///
/// ```text
/// .../Patient?_count=3&_elements=id?_cursor=…   // wrong: literal `?` mid-query
/// ```
///
/// and the spec-compliant
///
/// ```text
/// .../Patient?_count=3&_elements=id&_cursor=…
/// ```
fn replace_cursor_param(url: &str, cursor: &str) -> String {
    let base = strip_paging_params(url);
    let sep = if base.contains('?') { '&' } else { '?' };
    format!("{base}{sep}_cursor={cursor}")
}

/// Basic search provider for single resource type queries.
///
/// This trait provides search functionality for a single resource type,
/// corresponding to the FHIR search interaction:
/// `GET [base]/[type]?[parameters]`
///
/// # Example
///
/// ```ignore
/// use helios_persistence::core::SearchProvider;
/// use helios_persistence::types::{SearchQuery, SearchParameter, SearchParamType, SearchValue};
///
/// async fn search_patients<S: SearchProvider>(
///     storage: &S,
///     tenant: &TenantContext,
/// ) -> Result<(), StorageError> {
///     let query = SearchQuery::new("Patient")
///         .with_parameter(SearchParameter {
///             name: "name".to_string(),
///             param_type: SearchParamType::String,
///             modifier: None,
///             values: vec![SearchValue::eq("Smith")],
///             chain: vec![],
///             components: vec![],
///         })
///         .with_count(20);
///
///     let result = storage.search(tenant, &query).await?;
///
///     for resource in result.resources.items {
///         println!("Found: {}", resource.url());
///     }
///
///     Ok(())
/// }
/// ```
#[async_trait]
pub trait SearchProvider: ResourceStorage {
    /// Whether both `search` and `search_count` evaluate this query's reverse
    /// chains natively. The shared resolver retains eligible queries unchanged;
    /// all other queries continue through backend-independent resolution.
    fn supports_native_reverse_chains(&self, tenant: &TenantContext, query: &SearchQuery) -> bool {
        let _ = (tenant, query);
        false
    }

    /// Searches for resources matching the query.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context for this operation
    /// * `query` - The search query with parameters
    ///
    /// # Returns
    ///
    /// A search result with matching resources and pagination info.
    ///
    /// # Errors
    ///
    /// * `StorageError::Validation` - If the query contains invalid parameters
    /// * `StorageError::Search` - If a search feature is not supported
    /// * `StorageError::Tenant` - If the tenant doesn't have search permission
    async fn search(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
    ) -> StorageResult<SearchResult>;

    /// Returns one page of logical ids in `query.resource_type` for internal
    /// chain resolution. The page retains the same cursor as `search`.
    /// Backends may avoid loading resource bodies; the default keeps existing
    /// search behavior for providers without an id-only query path.
    async fn search_ids(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
    ) -> StorageResult<Page<String>> {
        Ok(self
            .search(tenant, query)
            .await?
            .resources
            .map(|resource| resource.id().to_string()))
    }

    /// The indexed values of the reference parameter `reference_param` on
    /// every current resource matching `query`, in one pass and without
    /// paging (#1930). Each value is the reference exactly as the search
    /// index stores it, which is what the chain resolver would extract from
    /// the resource itself. `None` means the provider has no such path for
    /// this query; the resolver then drains the matches page by page and
    /// extracts the references itself.
    ///
    /// Implemented by SQLite (from the reference index), Elasticsearch
    /// (a partitioned `terms` aggregation over `search_params.reference`)
    /// and MongoDB (an id-only drain of the matches, then their reference
    /// rows in the search index); `CompositeStorage` forwards it to its
    /// search provider.
    ///
    /// The read is one hop of a chain, so it has the hop's ceiling: an
    /// implementation fails with `SearchError::TooManyResults` once it has
    /// read more than `chain_resolver::max_hop_ids()` values, rather than
    /// collecting every value of a wide hop.
    async fn search_reference_values(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
        reference_param: &str,
    ) -> StorageResult<Option<Vec<String>>> {
        let _ = (tenant, query, reference_param);
        Ok(None)
    }

    /// Counts resources matching the query without returning them.
    ///
    /// This is more efficient than search when you only need the count.
    async fn search_count(&self, tenant: &TenantContext, query: &SearchQuery)
    -> StorageResult<u64>;

    /// Returns the search parameter registry **for a tenant**.
    ///
    /// Search-parameter resolution is tenant-scoped: every tenant sees the shared
    /// base params (embedded + spec + custom), plus its own stored (POSTed)
    /// params overlaid on top. So `acme1` and `acme2` may resolve searches
    /// against different parameter sets. The returned registry is the source of
    /// truth for param-type resolution (see [`crate::search::resolve_param_type`]);
    /// REST extractors and chained-search builders both consult it so they cannot
    /// disagree on whether a given param is a Date vs. Token vs. Reference, etc.
    ///
    /// Returns an owned `Arc` (cloned from the per-tenant cache); bind it to a
    /// local before `.read()`.
    /// PostgreSQL guarded writes and reindex use the persisted SearchParameter
    /// overlay under the tenant write gate. Mutating this cached registry
    /// directly does not change their authoritative indexing definitions.
    fn search_param_registry(&self, tenant: &TenantContext)
    -> Arc<RwLock<SearchParameterRegistry>>;

    /// Whether [`search`](Self::search) is really implemented, as opposed to
    /// answering `UnsupportedCapability`.
    ///
    /// Defaults to `true`: a type that implements the required `search` serves
    /// it. A storage whose `search` is a stub overrides this from its declared
    /// [`BackendCapability::BasicSearch`](crate::core::BackendCapability::BasicSearch)
    /// (standalone S3 does), and a wrapper that forwards `search` to an inner
    /// storage forwards this too; `CompositeStorage` answers for whichever
    /// provider its `search` reaches.
    ///
    /// The REST layer builds `GET /metadata` from this: `search-type` and the
    /// `searchParam` / `searchInclude` / `searchRevInclude` lists are advertised
    /// only where it is `true`, so the statement and the `501` a search request
    /// gets from a stub `search` cannot disagree (#514).
    fn supports_search(&self) -> bool {
        true
    }

    /// Whether this backend can evaluate `_contained=true|both` searches (which
    /// require contained-resource indexing). Defaults to `false`; backends that
    /// index `contained[]` entries override this. The REST layer uses it to
    /// reject `_contained` with `501` on backends that don't support it rather
    /// than silently returning an unfiltered result.
    fn supports_contained_search(&self) -> bool {
        false
    }

    /// Returns the search modifiers this backend actually honors for a given
    /// parameter type (e.g. `exact`, `contains` for strings; `not`, `in` for
    /// tokens). Used by the REST layer to advertise supported modifiers in the
    /// CapabilityStatement.
    ///
    /// Defaults to an empty list (advertise nothing); real search backends
    /// override this to reflect what their search implementation accepts so the
    /// CapabilityStatement stays honest.
    fn modifiers_for_param_type(&self, param_type: SearchParamType) -> Vec<&'static str> {
        let _ = param_type;
        Vec::new()
    }

    /// Whether [`search`](Self::search) serves the search parameter `code` of
    /// type `param_type` on `resource_type`, as opposed to refusing it.
    ///
    /// Defaults to `true`: every registered parameter is assumed served. A
    /// storage that refuses some parameters (a whole type, or one parameter
    /// such as `near`) overrides this, and a wrapper that forwards `search`
    /// forwards this too; `CompositeStorage` answers for whichever provider
    /// its `search` reaches.
    ///
    /// The REST layer builds `GET /metadata` from this, where
    /// [`supports_search`](Self::supports_search) is `true`: a parameter it
    /// answers `false` for is left out of `searchParam` (the common `_`
    /// parameters included), and a reference parameter it answers `false` for
    /// is left out of `searchInclude` and `searchRevInclude` too. FHIR's
    /// `searchParam` lists the "Search parameters for implementations to
    /// support and/or make use of"
    /// (<https://hl7.org/fhir/R4/capabilitystatement-definitions.html#CapabilityStatement.rest.resource.searchParam>),
    /// so a parameter every request for which is refused does not belong in it.
    ///
    /// A common `_` parameter is asked about with the type `/metadata`
    /// advertises for it, which is not always the registry's: `_text` and
    /// `_content` are asked as `special`, though R4's registry types them
    /// `string`. `_list` and `_in` are asked about as `_id` of type token,
    /// since the REST layer resolves both into an `_id` filter before
    /// [`search`](Self::search) is called.
    ///
    /// Only the parameters `/metadata` can list are asked about: each
    /// registered parameter whose code does not start with `_`, and the common
    /// ones above. A control or result parameter (`_sort`, `_count`,
    /// `_include`, `_has`, `_query`, `_type`, ...) is not, and the answer for
    /// one says nothing about whether `search` accepts it.
    fn serves_search_param(
        &self,
        resource_type: &str,
        code: &str,
        param_type: SearchParamType,
    ) -> bool {
        let _ = (resource_type, code, param_type);
        true
    }

    /// Makes every write this storage acknowledged before the call visible
    /// to a subsequent [`search`](Self::search) of the given resource types.
    ///
    /// A search normally reads whatever the index holds *now*; for most
    /// callers that is the right trade. A caller that resolves a write
    /// against existing content — a transaction's conditional reference
    /// (`Organization?identifier=…`), an `If-None-Exist` create — needs the
    /// index to reflect the writes the server already returned `201` for,
    /// or it rejects a legitimate request with a misleading "matches no
    /// existing resource" (#1047). Such a caller invokes this first.
    ///
    /// Backends whose index is written in the same transaction as the
    /// resource (SQLite, PostgreSQL, MongoDB) are consistent by construction
    /// and keep the default no-op. Elasticsearch refreshes the named indices
    /// so documents it has acknowledged become searchable without waiting for
    /// the refresh interval. A composite first drains its asynchronous sync
    /// queue up to this point, then delegates to its search backend.
    ///
    /// The cost is paid only by callers that ask for it, and only for the
    /// types they name; plain searches are untouched.
    async fn ensure_writes_visible(
        &self,
        tenant: &TenantContext,
        resource_types: &[&str],
    ) -> StorageResult<()> {
        let _ = (tenant, resource_types);
        Ok(())
    }
}

/// Every `special` search parameter code in the spec registry of each enabled
/// FHIR version (the repository's `data/` directory), with `_text` and
/// `_content`, which `/metadata` lists on every version. The backends' tests
/// check their `serves_search_param` answer for each against what their
/// `search` does with it (#2593).
#[cfg(test)]
pub(crate) fn special_search_param_codes() -> std::collections::BTreeSet<String> {
    let data_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
    let mut codes: std::collections::BTreeSet<String> =
        ["_text", "_content"].map(String::from).into();
    for version in FhirVersion::enabled_versions() {
        let definitions = crate::search::SearchParameterLoader::new(*version)
            .load_from_spec_file(&data_dir)
            .expect("spec SearchParameters");
        codes.extend(
            definitions
                .into_iter()
                .filter(|def| def.param_type == SearchParamType::Special)
                .map(|def| def.code),
        );
    }
    assert!(codes.contains("near"), "the spec registry was not read");
    codes
}

/// Search provider that supports searching across multiple resource types.
///
/// This extends [`SearchProvider`] to support system-level search:
/// `GET [base]?[parameters]`
///
/// Nothing calls this over HTTP yet: `helios-rest` does not route system-level
/// search and refuses it with `501` (#1338). Only the SQLite and PostgreSQL
/// backends implement the trait.
#[async_trait]
pub trait MultiTypeSearchProvider: SearchProvider {
    /// Searches across multiple resource types.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context for this operation
    /// * `resource_types` - The resource types to search (empty = all types)
    /// * `query` - The search query
    ///
    /// # Returns
    ///
    /// A search result with matching resources from all specified types.
    async fn search_multi(
        &self,
        tenant: &TenantContext,
        resource_types: &[&str],
        query: &SearchQuery,
    ) -> StorageResult<SearchResult>;
}

/// Search provider that supports _include.
///
/// _include adds referenced resources to the search results.
#[async_trait]
pub trait IncludeProvider: SearchProvider {
    /// Resolves _include directives for search results.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context for this operation
    /// * `resources` - The primary search results
    /// * `includes` - The include directives to resolve
    ///
    /// # Returns
    ///
    /// Resources referenced by the primary results according to the include directives.
    async fn resolve_includes(
        &self,
        tenant: &TenantContext,
        resources: &[StoredResource],
        includes: &[IncludeDirective],
    ) -> StorageResult<Vec<StoredResource>>;
}

/// Search provider that supports _revinclude.
///
/// _revinclude adds resources that reference the search results.
#[async_trait]
pub trait RevincludeProvider: SearchProvider {
    /// Resolves _revinclude directives for search results.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context for this operation
    /// * `resources` - The primary search results
    /// * `revincludes` - The revinclude directives to resolve
    ///
    /// # Returns
    ///
    /// Resources that reference the primary results according to the revinclude directives.
    async fn resolve_revincludes(
        &self,
        tenant: &TenantContext,
        resources: &[StoredResource],
        revincludes: &[IncludeDirective],
    ) -> StorageResult<Vec<StoredResource>>;
}

/// Maximum number of `:iterate` hops when transitively following includes,
/// guarding against reference cycles.
const MAX_INCLUDE_ITERATE_DEPTH: usize = 5;

/// Upper bound on resources fetched per internal include/revinclude query, to
/// avoid the default page size silently truncating included resources.
const INCLUDE_FETCH_LIMIT: u32 = 10_000;

/// Upper bound on the number of resources [`resolve_includes_iterate_continuation`]
/// will add, so a continuation hop over a large reverse set stays bounded the
/// same way the MongoDB backend's own cap bounds its first hop (#1061/#1063).
/// [`resolve_includes_iterative`]'s full pass keeps today's unbounded budget —
/// SQLite/Postgres behaviour is unchanged by this constant.
pub const MAX_ITERATE_INCLUDED: usize = 1000;

/// Resolves `_include`/`_revinclude` directives for a set of primary matches,
/// following `:iterate` directives transitively until no new resources are
/// found (bounded by [`MAX_INCLUDE_ITERATE_DEPTH`]). Included resources are
/// deduplicated by `type/id` and never include a primary match.
///
/// This is the single, backend-agnostic include-resolution path: every
/// backend's `IncludeProvider` implementation delegates here. SQLite,
/// Postgres and Elasticsearch call it directly from the REST layer, since
/// their `search()` does not resolve includes inline. MongoDB calls it inline
/// from within its own `search()` for hop 1 only (see
/// [`resolve_includes_iterate_continuation`] for how the REST layer finishes
/// any remaining `:iterate` hops in that case). References are extracted via
/// the search-parameter registry's FHIRPath expression — so parameters whose
/// name differs from the JSON field (e.g. Patient `organization` →
/// `managingOrganization`) resolve correctly — and the referenced resources
/// are fetched with `search()`. Only references the extractor has already
/// resolved to a `resource_type` + `resource_id` pair are followed;
/// conditional references (`Type?param=value`), `urn:` references, and
/// contained (`#`) references have no resolvable id and therefore never
/// produce an included resource.
///
/// Runs hop 1 (every directive) then `:iterate`-only hops, exactly as before
/// #1063 — unbounded budget, so SQLite/Postgres see no behaviour change. For a
/// backend that already resolved hop 1 inline, use
/// [`resolve_includes_iterate_continuation`] instead so hop 1 is not re-issued.
pub async fn resolve_includes_iterative<S>(
    provider: &S,
    tenant: &TenantContext,
    matches: &[StoredResource],
    includes: &[IncludeDirective],
) -> StorageResult<Vec<StoredResource>>
where
    S: SearchProvider + ?Sized,
{
    resolve_includes_iterative_inner(provider, tenant, matches, includes, &[], usize::MAX).await
}

/// Continues transitive `:iterate` resolution for a backend whose `search()`
/// already resolved hop 1 inline (only MongoDB does, through
/// [`resolve_includes_iterative`] with `iterate` cleared — #1063).
///
/// `already_included` is what the backend's own `search()` returned in
/// `SearchResult::included` (any [`is_include_truncation_marker`] entries are
/// ignored, both as seeds and as frontier). Hop 1 is **not** re-run: the
/// frontier starts at `already_included` and only directives carrying
/// `iterate` are applied, so a resource the backend already returned is never
/// fetched or counted twice. Bounded by [`MAX_ITERATE_INCLUDED`]; hitting the
/// bound appends a synthetic truncation marker (see
/// [`include_truncation_outcome`]) rather than growing without limit.
pub async fn resolve_includes_iterate_continuation<S>(
    provider: &S,
    tenant: &TenantContext,
    matches: &[StoredResource],
    includes: &[IncludeDirective],
    already_included: &[StoredResource],
) -> StorageResult<Vec<StoredResource>>
where
    S: SearchProvider + ?Sized,
{
    resolve_includes_iterative_inner(
        provider,
        tenant,
        matches,
        includes,
        already_included,
        MAX_ITERATE_INCLUDED,
    )
    .await
}

async fn resolve_includes_iterative_inner<S>(
    provider: &S,
    tenant: &TenantContext,
    matches: &[StoredResource],
    includes: &[IncludeDirective],
    already_included: &[StoredResource],
    max_included: usize,
) -> StorageResult<Vec<StoredResource>>
where
    S: SearchProvider + ?Sized,
{
    if matches.is_empty() || includes.is_empty() {
        return Ok(Vec::new());
    }

    let tenant_registry = provider.search_param_registry(tenant);
    // Includes extract `Reference` values only, which do not depend on the
    // FHIR version; the version decides only which dates are `instant`s.
    let extractor =
        SearchParameterExtractor::new(tenant_registry.clone(), FhirVersion::default_enabled());
    let key = |r: &StoredResource| format!("{}/{}", r.resource_type(), r.id());

    // Don't re-include primary matches, nor anything the backend already
    // returned (real resources only — never seed from a truncation marker).
    let mut seen: HashSet<String> = matches.iter().map(&key).collect();
    let real_already_included: Vec<StoredResource> = already_included
        .iter()
        .filter(|r| !is_include_truncation_marker(r))
        .cloned()
        .collect();
    for r in &real_already_included {
        seen.insert(key(r));
    }

    let mut included: Vec<StoredResource> = Vec::new();
    // Stored references may name a type of any enabled FHIR version.
    let known_types = crate::search::ResourceTypeScope::any_enabled();

    // No prior pass: behave exactly like the original single-entry-point
    // function (hop 1 applies every directive). A prior pass: hop 1 was
    // already done by the backend, so start the frontier there and only run
    // `:iterate` directives.
    let (mut frontier, mut first_hop): (Vec<StoredResource>, bool) =
        if real_already_included.is_empty() {
            (matches.to_vec(), true)
        } else {
            (real_already_included, false)
        };
    let mut depth = 0;
    let mut truncated_directive: Option<String> = None;

    loop {
        // First hop applies all directives; later hops only `:iterate` ones.
        let active: Vec<&IncludeDirective> =
            includes.iter().filter(|d| first_hop || d.iterate).collect();
        if active.is_empty() {
            break;
        }

        let mut fetched: Vec<StoredResource> = Vec::new();
        for directive in active {
            match directive.include_type {
                IncludeType::Include => {
                    // Forward: collect references from the frontier resources,
                    // then fetch the referenced resources by id.
                    let mut wanted: Vec<(String, String)> = Vec::new();
                    for res in &frontier {
                        if res.resource_type() != directive.source_type {
                            continue;
                        }
                        let def = tenant_registry
                            .read()
                            .get_param(res.resource_type(), &directive.search_param);
                        let Some(def) = def else { continue };
                        if let Ok(values) = extractor.extract_for_param(res.content(), &def) {
                            for v in values {
                                if let IndexValue::Reference {
                                    resource_type: Some(t),
                                    resource_id: Some(i),
                                    ..
                                } = v.value
                                {
                                    // The type is whatever precedes the `/` in
                                    // the stored `Reference.reference`: data,
                                    // not a checked name. A backend builds a
                                    // storage name from the type it is asked
                                    // to search (an Elasticsearch index
                                    // expression, where `*` and `,` select
                                    // other indices), so only a real resource
                                    // type is followed (#2923).
                                    if !known_types.contains(&t) {
                                        continue;
                                    }
                                    if let Some(target) = &directive.target_type {
                                        if &t != target {
                                            continue;
                                        }
                                    }
                                    wanted.push((t, i));
                                }
                            }
                        }
                    }
                    // Group ids by type and fetch each group.
                    let mut by_type: std::collections::HashMap<String, Vec<String>> =
                        std::collections::HashMap::new();
                    for (t, i) in wanted {
                        by_type.entry(t).or_default().push(i);
                    }
                    for (rtype, ids) in by_type {
                        let mut q = SearchQuery::new(&rtype).with_parameter(SearchParameter {
                            name: "_id".to_string(),
                            param_type: SearchParamType::Token,
                            modifier: None,
                            values: ids.iter().map(SearchValue::eq).collect(),
                            chain: vec![],
                            components: vec![],
                        });
                        q.count = Some(INCLUDE_FETCH_LIMIT);
                        let result = provider.search(tenant, &q).await?;
                        fetched.extend(result.resources.items);
                    }
                }
                IncludeType::Revinclude => {
                    // Reverse: find source resources that reference any frontier
                    // resource via the directive's reference parameter.
                    let refs: Vec<SearchValue> =
                        frontier.iter().map(|r| SearchValue::eq(key(r))).collect();
                    if refs.is_empty() {
                        continue;
                    }
                    let mut q =
                        SearchQuery::new(&directive.source_type).with_parameter(SearchParameter {
                            name: directive.search_param.clone(),
                            param_type: SearchParamType::Reference,
                            modifier: None,
                            values: refs,
                            chain: vec![],
                            components: vec![],
                        });
                    q.count = Some(INCLUDE_FETCH_LIMIT);
                    let result = provider.search(tenant, &q).await?;
                    fetched.extend(result.resources.items);
                }
            }
        }

        // Dedup against everything seen so far; newly-added become next frontier.
        // Bounded by `max_included` — for the full pass that bound is
        // `usize::MAX` so this never trips; for a continuation it caps the
        // total this call can add.
        let mut next = Vec::new();
        let mut hop_truncated = false;
        for r in fetched {
            let k = key(&r);
            if seen.contains(&k) {
                continue;
            }
            if included.len() >= max_included {
                hop_truncated = true;
                break;
            }
            seen.insert(k);
            next.push(r.clone());
            included.push(r);
        }
        if hop_truncated && truncated_directive.is_none() {
            let label = active_labels(includes, first_hop);
            truncated_directive = Some(label);
        }

        first_hop = false;
        depth += 1;
        frontier = next;
        if frontier.is_empty() || hop_truncated || depth >= MAX_INCLUDE_ITERATE_DEPTH {
            break;
        }
    }

    if let Some(label) = truncated_directive {
        let fhir_version = matches
            .first()
            .or(already_included.first())
            .map(|r| r.fhir_version())
            .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);
        included.push(include_truncation_outcome(
            tenant,
            fhir_version,
            max_included,
            &label,
            "the _include:iterate expansion limit is fixed and not configurable",
        ));
    }

    Ok(included)
}

/// Comma-joined `type:param[:iterate]` labels of the directives active for a
/// hop, for the truncation marker's diagnostics text.
fn active_labels(includes: &[IncludeDirective], first_hop: bool) -> String {
    includes
        .iter()
        .filter(|d| first_hop || d.iterate)
        .map(|d| {
            let kind = match d.include_type {
                IncludeType::Include => "_include",
                IncludeType::Revinclude => "_revinclude",
            };
            if d.iterate {
                format!("{kind}:iterate={}:{}", d.source_type, d.search_param)
            } else {
                format!("{kind}={}:{}", d.source_type, d.search_param)
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Search provider that supports terminology-aware modifiers.
///
/// These modifiers require integration with a terminology service:
/// - `:above` - Match codes above in the hierarchy
/// - `:below` - Match codes below in the hierarchy
/// - `:in` - Match codes in a value set
/// - `:not-in` - Match codes not in a value set
#[async_trait]
pub trait TerminologySearchProvider: SearchProvider {
    /// Expands a value set and returns member codes.
    ///
    /// # Arguments
    ///
    /// * `value_set_url` - The canonical URL of the value set
    ///
    /// # Returns
    ///
    /// A list of (system, code) pairs in the value set.
    async fn expand_value_set(&self, value_set_url: &str) -> StorageResult<Vec<(String, String)>>;

    /// Gets codes above the given code in the hierarchy.
    ///
    /// # Arguments
    ///
    /// * `system` - The code system URL
    /// * `code` - The code to find ancestors for
    ///
    /// # Returns
    ///
    /// Codes that are ancestors of the given code (including the code itself).
    async fn codes_above(&self, system: &str, code: &str) -> StorageResult<Vec<String>>;

    /// Gets codes below the given code in the hierarchy.
    ///
    /// # Arguments
    ///
    /// * `system` - The code system URL
    /// * `code` - The code to find descendants for
    ///
    /// # Returns
    ///
    /// Codes that are descendants of the given code (including the code itself).
    async fn codes_below(&self, system: &str, code: &str) -> StorageResult<Vec<String>>;
}

/// Search provider that supports full-text search.
///
/// Full-text search operations:
/// - `_text` - Search in the narrative
/// - `_content` - Search in the entire resource content
/// - `:text` modifier - Full-text search on token parameters
#[async_trait]
pub trait TextSearchProvider: SearchProvider {
    /// Performs a full-text search on resource narratives.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context for this operation
    /// * `resource_type` - The resource type to search
    /// * `text` - The text to search for
    /// * `pagination` - Pagination settings
    ///
    /// # Returns
    ///
    /// Resources with matching narrative text, ordered by relevance.
    async fn search_text(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        text: &str,
        pagination: &crate::types::Pagination,
    ) -> StorageResult<SearchResult>;

    /// Performs a full-text search on entire resource content.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context for this operation
    /// * `resource_type` - The resource type to search
    /// * `content` - The content to search for
    /// * `pagination` - Pagination settings
    ///
    /// # Returns
    ///
    /// Resources with matching content, ordered by relevance.
    async fn search_content(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        content: &str,
        pagination: &crate::types::Pagination,
    ) -> StorageResult<SearchResult>;
}

/// Marker trait for search providers that support all advanced features.
///
/// This is a convenience trait that combines all search capabilities.
pub trait FullSearchProvider:
    SearchProvider + MultiTypeSearchProvider + IncludeProvider + RevincludeProvider
{
}

// Blanket implementation for types that implement all required traits
impl<T> FullSearchProvider for T where
    T: SearchProvider + MultiTypeSearchProvider + IncludeProvider + RevincludeProvider
{
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{PageInfo, SearchEntryMode};
    use helios_fhir::FhirVersion;

    #[test]
    fn test_search_result_creation() {
        let page = Page::new(Vec::new(), PageInfo::end());
        let result = SearchResult::new(page);
        assert!(result.included.is_empty());
        assert!(result.total.is_none());
    }

    #[test]
    fn test_search_result_with_included() {
        let page = Page::new(Vec::new(), PageInfo::end());
        let result = SearchResult::new(page)
            .with_included(vec![StoredResource::new(
                "Patient",
                "123",
                crate::tenant::TenantId::new("t1"),
                serde_json::json!({}),
                FhirVersion::default(),
            )])
            .with_total(100);

        assert_eq!(result.included.len(), 1);
        assert_eq!(result.total, Some(100));
    }

    #[test]
    fn test_search_result_to_bundle() {
        let resource = StoredResource::new(
            "Patient",
            "123",
            crate::tenant::TenantId::new("t1"),
            serde_json::json!({"resourceType": "Patient", "id": "123"}),
            FhirVersion::default(),
        );

        let page = Page::new(vec![resource], PageInfo::end());
        let result = SearchResult::new(page).with_total(1);

        let bundle = result.to_bundle("http://example.com/fhir", "http://example.com/fhir/Patient");

        assert_eq!(bundle.total, Some(1));
        assert_eq!(bundle.entry.len(), 1);
        // No score recorded -> entry.search.score stays absent.
        assert!(bundle.entry[0].search.as_ref().unwrap().score.is_none());
    }

    #[test]
    fn test_search_result_to_bundle_attaches_score() {
        let resource = StoredResource::new(
            "Patient",
            "123",
            crate::tenant::TenantId::new("t1"),
            serde_json::json!({"resourceType": "Patient", "id": "123"}),
            FhirVersion::default(),
        );
        let page = Page::new(vec![resource], PageInfo::end());
        let mut scores = HashMap::new();
        scores.insert("Patient/123".to_string(), 0.875);
        let result = SearchResult::new(page).with_scores(scores);

        let bundle = result.to_bundle("http://example.com/fhir", "http://example.com/fhir/Patient");

        assert_eq!(bundle.entry.len(), 1);
        assert_eq!(
            bundle.entry[0].search.as_ref().unwrap().score,
            Some(0.875),
            "the matched entry carries Bundle.entry.search.score"
        );
    }

    /// Self-link has no query: cursor is appended with `?` (issue #69 bug 1).
    #[test]
    fn test_replace_cursor_param_no_query() {
        let url = replace_cursor_param("http://example.com/fhir/Patient", "abc");
        assert_eq!(url, "http://example.com/fhir/Patient?_cursor=abc");
    }

    /// Self-link already has params: cursor is joined with `&`, not `?`. This is
    /// the core regression — see issue #69. A literal `?` mid-query made
    /// `urljoin` percent-encode the cursor delimiter, breaking pagination.
    #[test]
    fn test_replace_cursor_param_with_existing_params() {
        let url = replace_cursor_param(
            "http://example.com/fhir/Patient?_count=3&_elements=id",
            "abc",
        );
        assert_eq!(
            url,
            "http://example.com/fhir/Patient?_count=3&_elements=id&_cursor=abc"
        );
    }

    /// When the self-link already carries the previous page's cursor (because
    /// the request URL is reused as the self link), the old cursor is dropped
    /// before the new one is appended — otherwise pages accumulate stale
    /// cursors and the next link grows unbounded.
    #[test]
    fn test_replace_cursor_param_replaces_existing_cursor() {
        let url = replace_cursor_param(
            "http://example.com/fhir/Patient?_count=3&_cursor=old&_elements=id",
            "new",
        );
        assert!(url.starts_with("http://example.com/fhir/Patient?"));
        assert!(url.contains("_count=3"));
        assert!(url.contains("_elements=id"));
        assert!(url.contains("_cursor=new"));
        assert!(!url.contains("_cursor=old"));
        assert_eq!(url.matches("_cursor=").count(), 1);
    }

    /// An inherited `_offset` from the request URL must not survive into a
    /// cursor-based link: `_offset` and `_cursor` are mutually exclusive
    /// pagination modes, and a link carrying both is misleading.
    #[test]
    fn test_replace_cursor_param_drops_offset() {
        let url =
            replace_cursor_param("http://example.com/fhir/Patient?_offset=10&_count=3", "abc");
        assert!(url.contains("_count=3"));
        assert!(url.contains("_cursor=abc"));
        assert!(!url.contains("_offset="));
        assert_eq!(url.matches("_cursor=").count(), 1);
    }

    /// When the only inherited paging parameter is `_offset`, dropping it must
    /// not leave a stray `&` or `?`: the result is exactly `?_cursor=…`.
    #[test]
    fn test_replace_cursor_param_only_offset_yields_single_param() {
        let url = replace_cursor_param("http://example.com/fhir/Patient?_offset=10", "abc");
        assert_eq!(url, "http://example.com/fhir/Patient?_cursor=abc");
    }

    /// `to_bundle` should produce a `next` link whose URL contains exactly one
    /// `_cursor` and uses `&` between query params.
    #[test]
    fn test_to_bundle_next_link_format() {
        let page = Page::new(
            Vec::<StoredResource>::new(),
            PageInfo {
                next_cursor: Some("CURSOR_VALUE".to_string()),
                previous_cursor: None,
                total: None,
                has_next: true,
                has_previous: false,
            },
        );
        let result = SearchResult::new(page);

        let bundle = result.to_bundle(
            "http://example.com/fhir",
            "http://example.com/fhir/Patient?_count=3&_elements=id",
        );

        let next = bundle
            .link
            .iter()
            .find(|l| l.relation == "next")
            .expect("next link present");
        assert_eq!(
            next.url,
            "http://example.com/fhir/Patient?_count=3&_elements=id&_cursor=CURSOR_VALUE"
        );
        assert_eq!(
            next.url.matches('?').count(),
            1,
            "exactly one '?' delimiter"
        );
    }

    /// Parameter-sorted MongoDB pages report `has_next` without a cursor.
    /// The REST conversion must still give clients a link to the next page.
    #[test]
    fn test_into_bundle_offset_page_has_next_link_without_cursor() {
        let resources = [("sort-a", "1970-01-01"), ("sort-b", "1980-01-01")]
            .into_iter()
            .map(|(id, birth_date)| {
                StoredResource::new(
                    "Patient",
                    id,
                    crate::tenant::TenantId::new("t1"),
                    serde_json::json!({
                        "resourceType": "Patient",
                        "id": id,
                        "birthDate": birth_date
                    }),
                    FhirVersion::default(),
                )
            })
            .collect();
        let result = SearchResult::new(Page::new(
            resources,
            PageInfo {
                next_cursor: None,
                previous_cursor: None,
                total: Some(3),
                has_next: true,
                has_previous: false,
            },
        ))
        .with_total(3);

        let bundle = result.into_bundle(
            "http://example.com/fhir",
            "http://example.com/fhir/Patient?_sort=birthdate&_count=2",
        );

        assert_eq!(bundle.entry.len(), 2);
        let next = bundle
            .link
            .iter()
            .find(|link| link.relation == "next")
            .expect("an offset page with more matches must provide a next link");
        assert_eq!(
            next.url,
            "http://example.com/fhir/Patient?_sort=birthdate&_count=2&_offset=2"
        );
    }

    #[test]
    fn test_offset_pagination_links_across_pages() {
        for (offset, matches, has_next, has_previous, next, previous) in [
            (0, 2, true, false, Some(2), None),
            (2, 2, true, true, Some(4), Some(0)),
            (4, 1, false, true, None, Some(2)),
            (6, 0, false, true, None, Some(4)),
            (0, 1, false, false, None, None),
        ] {
            let resources = (0..matches)
                .map(|id| {
                    StoredResource::new(
                        "Patient",
                        id.to_string(),
                        crate::tenant::TenantId::new("t1"),
                        serde_json::json!({"resourceType": "Patient", "id": id.to_string()}),
                        FhirVersion::default(),
                    )
                })
                .collect();
            let result = SearchResult::new(Page::new(
                resources,
                PageInfo {
                    next_cursor: None,
                    previous_cursor: None,
                    total: None,
                    has_next,
                    has_previous,
                },
            ))
            .with_included(vec![StoredResource::new(
                "Organization",
                "included",
                crate::tenant::TenantId::new("t1"),
                serde_json::json!({"resourceType": "Organization", "id": "included"}),
                FhirVersion::default(),
            )]);
            let first = "http://example.com/fhir/Patient?_sort=birthdate&_count=2";
            let self_link = format!("{first}&_offset={offset}");
            // Both public conversions share the link builder. Included entries
            // must not increase the next offset, and totals are not required.
            for bundle in [
                result.to_bundle("http://example.com/fhir", &self_link),
                result.into_bundle("http://example.com/fhir", &self_link),
            ] {
                for (relation, expected) in [
                    ("self", Some(self_link.clone())),
                    ("next", next.map(|n| format!("{first}&_offset={n}"))),
                    ("previous", previous.map(|n| format!("{first}&_offset={n}"))),
                    (
                        "first",
                        (has_next || has_previous).then(|| first.to_string()),
                    ),
                ] {
                    let urls: Vec<&str> = bundle
                        .link
                        .iter()
                        .filter(|link| link.relation == relation)
                        .map(|link| link.url.as_str())
                        .collect();
                    assert_eq!(
                        urls,
                        expected.as_deref().into_iter().collect::<Vec<_>>(),
                        "offset={offset}, relation={relation}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_cursor_request_without_outgoing_cursors_gets_no_offset_links() {
        let result = SearchResult::new(Page::new(
            Vec::new(),
            PageInfo {
                next_cursor: None,
                previous_cursor: None,
                total: None,
                has_next: false,
                has_previous: true,
            },
        ));
        let bundle = result.into_bundle(
            "http://example.com/fhir",
            "http://example.com/fhir/Patient?_cursor=last-page&_count=2",
        );
        assert!(bundle.link.iter().all(|link| link.relation == "self"));
    }

    /// The `previous` offset steps back by the page size the search ran with,
    /// which the REST layer derives from `_count`, its default and its maximum.
    #[test]
    fn test_offset_previous_link_uses_the_effective_page_size() {
        let page = |matches: usize| {
            let resources = (0..matches)
                .map(|id| {
                    StoredResource::new(
                        "Patient",
                        id.to_string(),
                        crate::tenant::TenantId::new("t1"),
                        serde_json::json!({"resourceType": "Patient", "id": id.to_string()}),
                        FhirVersion::default(),
                    )
                })
                .collect();
            SearchResult::new(Page::new(
                resources,
                PageInfo {
                    next_cursor: None,
                    previous_cursor: None,
                    total: None,
                    has_next: false,
                    has_previous: true,
                },
            ))
        };
        let previous = |bundle: &SearchBundle| {
            bundle
                .link
                .iter()
                .find(|link| link.relation == "previous")
                .map(|link| link.url.clone())
        };
        let base = "http://example.com/fhir";

        // `_count` omitted: the REST default (20) applies.
        let bundle = page(20).into_bundle_with_page_size(
            base,
            "http://example.com/fhir/Patient?_sort=birthdate&_offset=40",
            Some(20),
        );
        assert_eq!(
            previous(&bundle).as_deref(),
            Some("http://example.com/fhir/Patient?_sort=birthdate&_offset=20")
        );

        // `_count` above the maximum: the clamped size (1000) applies, not 5000.
        let bundle = page(3).to_bundle_with_page_size(
            base,
            "http://example.com/fhir/Patient?_sort=birthdate&_count=5000&_offset=2000",
            Some(1000),
        );
        assert_eq!(
            previous(&bundle).as_deref(),
            Some("http://example.com/fhir/Patient?_sort=birthdate&_count=5000&_offset=1000")
        );

        // No page size and no `_count`: the step is unknown, so no `previous`.
        let bundle = page(1).into_bundle(
            base,
            "http://example.com/fhir/Patient?_sort=birthdate&_offset=40",
        );
        assert_eq!(previous(&bundle), None);
    }

    #[test]
    fn test_offset_links_do_not_loop_on_zero_count_or_empty_pages() {
        for (self_link, page_size, matches, zero_count) in [
            (
                "http://example.com/Patient?_count=0&_offset=2",
                None,
                0,
                true,
            ),
            (
                "http://example.com/Patient?_count=2&_offset=2",
                Some(0),
                0,
                true,
            ),
            (
                "http://example.com/Patient?_count=2&_offset=2",
                Some(2),
                0,
                false,
            ),
            (
                "http://example.com/Patient?_count=2&_offset=18446744073709551615",
                Some(2),
                1,
                false,
            ),
        ] {
            let resources = (0..matches)
                .map(|id| {
                    StoredResource::new(
                        "Patient",
                        id.to_string(),
                        crate::tenant::TenantId::new("t1"),
                        serde_json::json!({"resourceType": "Patient", "id": id.to_string()}),
                        FhirVersion::default(),
                    )
                })
                .collect();
            let result = SearchResult::new(Page::new(
                resources,
                PageInfo {
                    next_cursor: None,
                    previous_cursor: None,
                    total: None,
                    has_next: true,
                    has_previous: true,
                },
            ));
            for bundle in [
                result.to_bundle_with_page_size("http://example.com", self_link, page_size),
                result.into_bundle_with_page_size("http://example.com", self_link, page_size),
            ] {
                assert!(bundle.link.iter().all(|link| link.relation != "next"));
                if zero_count {
                    assert!(bundle.link.iter().all(|link| link.relation == "self"));
                }
            }
        }
    }

    #[test]
    fn test_offset_links_decode_last_control_value_and_preserve_other_parameters() {
        let result = SearchResult::new(Page::new(
            vec![StoredResource::new(
                "Patient",
                "p1",
                crate::tenant::TenantId::new("t1"),
                serde_json::json!({"resourceType": "Patient", "id": "p1"}),
                FhirVersion::default(),
            )],
            PageInfo {
                next_cursor: None,
                previous_cursor: None,
                total: None,
                has_next: true,
                has_previous: true,
            },
        ));
        let base = "http://example.com/Patient?name=A%26B&name=C+D&_count=9&%5Fcount=%2B2";
        let self_link = format!("{base}&_offset=100&%5Foffset=%2B4");
        for bundle in [
            result.to_bundle("http://example.com", &self_link),
            result.into_bundle("http://example.com", &self_link),
        ] {
            for (relation, expected) in [
                ("next", format!("{base}&_offset=5")),
                ("previous", format!("{base}&_offset=2")),
                ("first", base.to_string()),
            ] {
                assert_eq!(
                    bundle
                        .link
                        .iter()
                        .find(|link| link.relation == relation)
                        .map(|link| link.url.as_str()),
                    Some(expected.as_str())
                );
            }
        }
    }

    #[test]
    fn test_encoded_cursor_request_gets_no_offset_fallback() {
        let result = SearchResult::new(Page::new(
            Vec::new(),
            PageInfo {
                next_cursor: None,
                previous_cursor: None,
                total: None,
                has_next: true,
                has_previous: true,
            },
        ));
        let self_link = "http://example.com/Patient?%5Fcursor=last-page&_count=2";
        for bundle in [
            result.to_bundle("http://example.com", self_link),
            result.into_bundle("http://example.com", self_link),
        ] {
            assert!(bundle.link.iter().all(|link| link.relation == "self"));
        }
        assert_eq!(
            replace_cursor_param(
                "http://example.com/Patient?name=A%26B&%5Fcursor=old&%5Foffset=2",
                "new"
            ),
            "http://example.com/Patient?name=A%26B&_cursor=new"
        );
    }

    /// A request made with `_offset` must not leak into the cursor-based
    /// `next`/`previous` links: those carry `_cursor` only. The `first` link
    /// (built via `strip_paging_params`) must carry neither `_offset` nor
    /// `_cursor`.
    #[test]
    fn test_to_bundle_links_from_offset_request_carry_no_offset() {
        let page = Page::new(
            Vec::<StoredResource>::new(),
            PageInfo {
                next_cursor: Some("N".to_string()),
                previous_cursor: Some("P".to_string()),
                total: None,
                has_next: true,
                has_previous: true,
            },
        );
        let result = SearchResult::new(page);

        let bundle = result.to_bundle(
            "http://example.com/fhir",
            "http://example.com/fhir/Patient?_count=3&_offset=3",
        );

        let next = bundle
            .link
            .iter()
            .find(|l| l.relation == "next")
            .expect("next link present");
        let previous = bundle
            .link
            .iter()
            .find(|l| l.relation == "previous")
            .expect("previous link present");
        let first = bundle
            .link
            .iter()
            .find(|l| l.relation == "first")
            .expect("first link present");

        assert!(!next.url.contains("_offset="));
        assert!(next.url.contains("_count=3"));
        assert_eq!(next.url.matches("_cursor=").count(), 1);
        assert!(next.url.contains("_cursor=N"));

        assert!(!previous.url.contains("_offset="));
        assert!(previous.url.contains("_count=3"));
        assert_eq!(previous.url.matches("_cursor=").count(), 1);
        assert!(previous.url.contains("_cursor=P"));

        assert!(!first.url.contains("_offset="));
        assert!(!first.url.contains("_cursor="));
    }

    fn test_tenant() -> TenantContext {
        TenantContext::new(
            crate::tenant::TenantId::new("t1"),
            crate::tenant::TenantPermissions::full_access(),
        )
    }

    /// #1061: a truncation marker in `included` must become a `search.mode =
    /// outcome` entry (no `fullUrl`, no `id` on the resource) rather than an
    /// ordinary `include` entry — both via `to_bundle` and `into_bundle`. This
    /// is the defensive fallback for non-REST callers (e.g. compartment
    /// search) that build a bundle straight from `SearchResult` without
    /// draining markers themselves.
    #[test]
    fn truncation_outcome_becomes_an_outcome_entry() {
        let tenant = test_tenant();
        let patient = StoredResource::new(
            "Patient",
            "123",
            tenant.tenant_id().clone(),
            serde_json::json!({"resourceType": "Patient", "id": "123"}),
            FhirVersion::default(),
        );
        let marker = include_truncation_outcome(
            &tenant,
            FhirVersion::default(),
            5,
            "_revinclude=Observation:subject",
            "increase the limit",
        );
        assert!(is_include_truncation_marker(&marker));
        assert!(!is_include_truncation_marker(&patient));

        let page = Page::new(Vec::new(), PageInfo::end());
        let result = SearchResult::new(page).with_included(vec![patient.clone(), marker.clone()]);

        // to_bundle (borrowing)
        let bundle = result.to_bundle("http://example.com/fhir", "http://example.com/fhir/Patient");
        assert_eq!(bundle.entry.len(), 2);

        let outcome_entries: Vec<_> = bundle
            .entry
            .iter()
            .filter(|e| e.search.as_ref().map(|s| s.mode) == Some(SearchEntryMode::Outcome))
            .collect();
        assert_eq!(outcome_entries.len(), 1, "exactly one outcome entry");
        let outcome_entry = outcome_entries[0];
        assert!(
            outcome_entry.full_url.is_none(),
            "outcome entry must not carry a fullUrl"
        );
        let resource = outcome_entry.resource.as_ref().expect("resource present");
        assert_eq!(resource["resourceType"], "OperationOutcome");
        assert!(
            resource.get("id").is_none(),
            "marker resource must carry no id in the bundle (rewrite_bundle_full_urls skips id-less resources)"
        );
        assert_eq!(resource["issue"][0]["severity"], "warning");
        assert!(
            resource["issue"][0]["diagnostics"]
                .as_str()
                .unwrap()
                .contains('5'),
            "diagnostics should name the limit"
        );

        let include_entries: Vec<_> = bundle
            .entry
            .iter()
            .filter(|e| e.search.as_ref().map(|s| s.mode) == Some(SearchEntryMode::Include))
            .collect();
        assert_eq!(include_entries.len(), 1, "Patient stays an include entry");

        // into_bundle (owning) — same assertions.
        let page2 = Page::new(Vec::new(), PageInfo::end());
        let result2 = SearchResult::new(page2).with_included(vec![patient, marker]);
        let bundle2 =
            result2.into_bundle("http://example.com/fhir", "http://example.com/fhir/Patient");
        assert_eq!(bundle2.entry.len(), 2);
        let outcome_entries2: Vec<_> = bundle2
            .entry
            .iter()
            .filter(|e| e.search.as_ref().map(|s| s.mode) == Some(SearchEntryMode::Outcome))
            .collect();
        assert_eq!(outcome_entries2.len(), 1);
        assert!(outcome_entries2[0].full_url.is_none());
        assert_eq!(
            outcome_entries2[0].resource.as_ref().unwrap()["resourceType"],
            "OperationOutcome"
        );
        let include_entries2: Vec<_> = bundle2
            .entry
            .iter()
            .filter(|e| e.search.as_ref().map(|s| s.mode) == Some(SearchEntryMode::Include))
            .collect();
        assert_eq!(include_entries2.len(), 1);
    }
}

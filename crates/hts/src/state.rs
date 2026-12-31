//! Shared application state injected into Axum handlers.
//!
//! The [`AppState`] struct is generic over the concrete [`TerminologyBackend`]
//! implementation so that the SQLite and PostgreSQL paths can reuse the same
//! handler bodies.  It also carries the raw FHIR resource store used by CRUD
//! handlers. CRUD commits the raw resource, history, and normalized terminology
//! through one backend transaction.
//!
//! [`TerminologyBackend`]: crate::traits::TerminologyBackend

use std::borrow::Borrow;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hash};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use crate::operations::batch::{BATCH_SLOTS, BATCH_WAITERS_PER_SLOT};
use crate::operations::closure::CLOSURE_SLOTS;
use crate::slots::{RequestSlots, SLOT_WAIT};
use crate::traits::TerminologyBackend;
use bytes::Bytes;
use helios_persistence::ResourceStorage;
#[cfg(feature = "postgres")]
use helios_persistence::backends::postgres::PostgresBackend;
#[cfg(feature = "sqlite")]
use helios_persistence::backends::sqlite::SqliteBackend;
use helios_persistence::core::VersionedStorage;
use indexmap::IndexMap;

/// Key for the in-process `$expand` result cache.
///
/// Covers both URL-based expansions (`url` parameter) and inline-ValueSet
/// expansions (ad-hoc POST with a `valueSet` body — the body is serialised
/// to compact JSON for comparison, which is stable because k6 sends identical
/// bytes every iteration).
#[derive(Hash, Eq, PartialEq, Clone)]
pub struct ExpandCacheKey {
    /// Exact instance selection, distinct from canonical latest-version lookup.
    pub selected_value_set_id: Option<String>,
    /// Canonical ValueSet URL, or compact JSON of the inline `valueSet` body.
    pub url_or_body: String,
    /// Text filter (`""` when absent).
    pub filter: String,
    /// Requested page size (`u32::MAX` when absent, i.e. "all").
    pub count: u32,
    /// Zero-based page offset (`0` when absent).
    pub offset: u32,
    /// Whether a hierarchical (tree) expansion was requested.
    pub hierarchical: bool,
    /// Serialised, name-sorted form of the input parameters (excluding the
    /// `url` / `valueSet` discriminators already captured in `url_or_body`).
    /// Two requests with the same target ValueSet but different "extra" inputs
    /// (e.g. `excludeNested`, `displayLanguage`, `includeDesignations`) must
    /// yield distinct cache entries because the response echoes those inputs
    /// in `expansion.parameter`.
    pub extra_params: String,
}

/// Bytes a cache key or value is charged against its cache's budget.
pub trait CacheCost {
    fn cache_cost(&self) -> usize;
}

impl CacheCost for String {
    fn cache_cost(&self) -> usize {
        self.len()
    }
}

impl CacheCost for Bytes {
    fn cache_cost(&self) -> usize {
        self.len()
    }
}

impl CacheCost for ExpandCacheKey {
    fn cache_cost(&self) -> usize {
        self.selected_value_set_id.as_ref().map_or(0, String::len)
            + self.url_or_body.len()
            + self.filter.len()
            + self.extra_params.len()
    }
}

impl CacheCost for serde_json::Value {
    fn cache_cost(&self) -> usize {
        json_cost(self)
    }
}

impl<T: CacheCost> CacheCost for Arc<T> {
    fn cache_cost(&self) -> usize {
        T::cache_cost(self)
    }
}

pub(crate) fn json_cost(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::String(s) => 8 + s.len(),
        serde_json::Value::Array(items) => 16 + items.iter().map(json_cost).sum::<usize>(),
        serde_json::Value::Object(map) => {
            16 + map
                .iter()
                .map(|(k, v)| k.len() + json_cost(v))
                .sum::<usize>()
        }
        _ => 8,
    }
}

/// Largest key a handler-tier cache admits.
pub const CACHE_MAX_KEY_BYTES: usize = 16 * 1024;
/// Largest value a cache admits unless it sets its own limit with
/// [`BoundedCache::with_max_value_bytes`].
pub const CACHE_MAX_VALUE_BYTES: usize = 32 * 1024 * 1024;

/// A map that keeps the bytes it retains within a budget, on top of an
/// entry-count limit. Keys and values are charged by [`CacheCost`]; a key
/// above [`CACHE_MAX_KEY_BYTES`], a value above the cache's value limit
/// ([`CACHE_MAX_VALUE_BYTES`] by default), or an entry larger than the whole
/// budget is not stored.
///
/// A new key that does not fit makes room by evicting existing entries, one
/// at a time, until it does. Each victim is drawn uniformly at random from the
/// entries present (random replacement), so every entry, old or new, is
/// equally likely to leave: a burst of throwaway keys displaces entries only
/// while it lasts, and the keys requested afterwards settle back in. Reads
/// take a shared lock, so no recency is tracked. Every entry also leaves
/// through [`BoundedCache::clear`].
///
/// The entries live in an [`IndexMap`] so that a victim can be picked by
/// position. Taking the first entry a `HashMap` iterates is not a substitute:
/// that is always the lowest occupied bucket, so the entries that hash high
/// are never reached and each new key becomes the next victim.
pub struct BoundedCache<K, V> {
    /// Each value with the bytes its entry is charged: measuring a large
    /// value again when it leaves would cost as much as when it came.
    map: IndexMap<K, (V, usize)>,
    bytes: usize,
    budget: usize,
    max_entries: usize,
    max_value_bytes: usize,
    /// xorshift64 state for picking eviction victims; never zero.
    rng: u64,
}

impl<K: Eq + Hash + CacheCost, V: CacheCost> BoundedCache<K, V> {
    pub fn new(max_entries: usize, budget: usize) -> Self {
        Self {
            map: IndexMap::new(),
            bytes: 0,
            budget,
            max_entries,
            max_value_bytes: CACHE_MAX_VALUE_BYTES,
            // `RandomState` is seeded per instance from the OS, so the
            // victim sequence differs per cache and per process.
            rng: RandomState::new().hash_one(0u8) | 1,
        }
    }

    /// Replaces how many bytes one value may take.
    pub fn with_max_value_bytes(mut self, bytes: usize) -> Self {
        self.max_value_bytes = bytes;
        self
    }

    pub fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.map.get(key).map(|(value, _)| value)
    }

    /// Store `value` under `key`; `false` when the entry was not admitted. A
    /// key that is already present keeps its current value. A new key that
    /// does not fit evicts existing entries until it does; an entry that
    /// could not fit in an empty cache is refused and evicts nothing.
    pub fn insert(&mut self, key: K, value: V) -> bool {
        let value_bytes = value.cache_cost();
        self.insert_measured(key, value, value_bytes).0
    }

    /// [`Self::insert`] for a value whose [`CacheCost`] is `value_bytes`, with
    /// the entries that were evicted for it. When the cache is behind a lock
    /// and its values are large, measure them before taking the lock and drop
    /// the evicted ones after releasing it.
    pub fn insert_measured(&mut self, key: K, value: V, value_bytes: usize) -> (bool, Vec<(K, V)>) {
        let mut evicted = Vec::new();
        let key_bytes = key.cache_cost();
        if key_bytes > CACHE_MAX_KEY_BYTES || value_bytes > self.max_value_bytes {
            return (false, evicted);
        }
        if self.map.contains_key(&key) {
            return (true, evicted);
        }
        let cost = key_bytes + value_bytes;
        if self.max_entries == 0 || cost > self.budget {
            return (false, evicted);
        }
        while self.map.len() >= self.max_entries || self.bytes.saturating_add(cost) > self.budget {
            match self.evict_one() {
                Some(victim) => evicted.push(victim),
                None => return (false, evicted),
            }
        }
        self.map.insert(key, (value, cost));
        self.bytes += cost;
        (true, evicted)
    }

    /// Remove one entry chosen uniformly at random and release its charge;
    /// `None` when the cache is already empty.
    fn evict_one(&mut self) -> Option<(K, V)> {
        if self.map.is_empty() {
            return None;
        }
        // xorshift64; the modulo bias is negligible at these sizes.
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        let index = (self.rng % self.map.len() as u64) as usize;
        let (key, (value, cost)) = self.map.swap_remove_index(index)?;
        self.bytes = self.bytes.saturating_sub(cost);
        Some((key, value))
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.bytes = 0;
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Bytes currently charged to the budget.
    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

/// Thread-safe in-process cache for `$expand` responses.
///
/// Keyed on [`ExpandCacheKey`]; values are pre-serialized FHIR JSON bytes
/// stored as [`bytes::Bytes`] — a reference-counted buffer that can be cloned
/// in O(1) and sent as an HTTP body without an extra allocation.
/// Bounded to [`EXPAND_CACHE_MAX`] entries; once full, a new entry evicts an
/// existing one (see [`BoundedCache`]).
pub type ExpandCache = Arc<RwLock<BoundedCache<ExpandCacheKey, Bytes>>>;

pub const EXPAND_CACHE_MAX: usize = 2048;
/// Bytes the inner `$expand` cache may retain.
pub const EXPAND_CACHE_BUDGET_BYTES: usize = 256 * 1024 * 1024;
/// Maximum number of ValueSet URLs to remember as definitively absent.
pub const NOT_FOUND_CACHE_MAX: usize = 10_000;

/// Negative-result cache: canonical request key → the NotFound message that
/// request produced, so a repeat is answered without touching the store and
/// with the same text as the first miss.
///
/// Two instances exist. `$expand` keys on the ValueSet URL together with every
/// parameter that decides *which* definition is looked up (version, `date`):
/// a miss for one version or one date says nothing about the URL as a whole.
/// `$lookup` keys on its canonical request key.  Both are bounded to
/// [`NOT_FOUND_CACHE_MAX`] entries and [`NOT_FOUND_CACHE_BUDGET_BYTES`], refuse
/// a key above [`CACHE_MAX_KEY_BYTES`], and are cleared together with [`ExpandCache`]
/// after every terminology write.
pub type NotFoundCache = Arc<RwLock<BoundedCache<String, String>>>;

/// Bytes each negative cache may retain (keys plus messages).
pub const NOT_FOUND_CACHE_BUDGET_BYTES: usize = 16 * 1024 * 1024;

/// The handler-cache epoch a request started in.
///
/// A request computes its response from the store and then offers it to a
/// handler cache. If a terminology write lands in between, that response
/// describes the store as it was before the write, and inserting it after the
/// write's [`AppState::clear_expand_cache`] would serve it until the next
/// write. Each request therefore takes a `CacheEpoch` before it reads the
/// store and inserts only while [`CacheEpoch::is_current`] holds, checked
/// under the cache's write lock.
#[derive(Clone, Debug)]
pub struct CacheEpoch {
    counter: Arc<AtomicU64>,
    seen: u64,
}

impl CacheEpoch {
    /// `true` while no [`AppState::clear_expand_cache`] has run since this
    /// epoch was taken. Call it while holding the write lock of the cache
    /// being filled: the clear advances the counter before it takes that
    /// lock, so an insert that passes this check is either wiped by the clear
    /// or was computed after it.
    pub fn is_current(&self) -> bool {
        self.counter.load(Ordering::SeqCst) == self.seen
    }
}

/// Thread-safe per-AppState cache for fully-assembled `$validate-code` JSON
/// responses (both `CodeSystem/$validate-code` and `ValueSet/$validate-code`).
///
/// The cache lives at the *handler* layer — above every supplement / VS-import
/// pre-flight helper — so a warm hit on these endpoints skips ALL of:
/// `enforce_vs_supplement_extensions`, `detect_bad_vs_import`,
/// `resolve_supplements`, `supplement_url_in_coding_error`, and the per-system
/// `validate_code` backend call.
///
/// Keyed on a canonical, name-sorted serialisation of every input parameter
/// that influences the response.  Values are stored as `Arc<Value>` so warm
/// hits clone an Arc rather than re-serialising the whole tree.
///
/// Bounded to [`VALIDATE_CODE_HANDLER_CACHE_MAX`] entries — once full a new
/// entry evicts an existing one (see [`BoundedCache`]).  Cleared alongside
/// [`ExpandCache`] on bundle
/// import / CRUD writes via [`AppState::clear_expand_cache`].
pub type ValidateCodeHandlerCache = Arc<RwLock<BoundedCache<String, Arc<serde_json::Value>>>>;

/// Maximum number of cached `$validate-code` handler responses (per direction —
/// CS path and VS path each have their own map).
pub const VALIDATE_CODE_HANDLER_CACHE_MAX: usize = 16384;
/// Bytes each `$validate-code` handler cache may retain.
pub const VALIDATE_CODE_HANDLER_CACHE_BUDGET_BYTES: usize = 64 * 1024 * 1024;

/// Thread-safe per-AppState cache for fully-assembled `$expand` JSON bytes,
/// keyed at the *handler* layer above every `process_expand` pre-flight step
/// (URL parse, `useSupplement` resolution, `tx-resource` shortcut, the inner
/// `expand_cache` build, …).  A warm hit returns the previously-serialised
/// `Bytes` directly via O(1) Arc clone — no `serde_json::to_vec` call,
/// no backend round-trip, no helper overhead.
///
/// Keyed on a canonical, name-sorted serialisation of every input parameter
/// that influences the response.  Values are stored as [`Bytes`] which already
/// share their backing buffer reference-counted style.
///
/// Bounded to [`EXPAND_HANDLER_CACHE_MAX`] entries — once full a new entry
/// evicts an existing one.  Cleared alongside [`ExpandCache`] on bundle import /
/// CRUD writes via [`AppState::clear_expand_cache`].
pub type ExpandHandlerCache = Arc<RwLock<BoundedCache<String, Bytes>>>;

/// Maximum number of cached `$expand` handler responses.
pub const EXPAND_HANDLER_CACHE_MAX: usize = 16384;
/// Bytes each `$expand` handler cache may retain.
pub const EXPAND_HANDLER_CACHE_BUDGET_BYTES: usize = 256 * 1024 * 1024;

/// Thread-safe per-AppState cache for fully-assembled `$lookup` JSON values,
/// keyed at the *handler* layer above every `process_lookup` pre-flight step
/// (supplement resolution, `backend.lookup` call, `code_system_language`
/// lookup, FHIR `Parameters` assembly).  Warm hits clone an `Arc<Value>`
/// rather than re-running the backend round-trips and FHIR builder.
///
/// LK01-04 hot path: each VU replays the same `(system, code, version,
/// displayLanguage, property...)` tuple across 50 VUs over a 30 s run.  The
/// backend has its own `lookup_response_cache`, but a request still pays for
/// supplement resolution, the synthesised `preferredForLanguage` designation,
/// and the Parameters builder.  This cache short-circuits ALL of that.
///
/// Bounded to [`LOOKUP_HANDLER_CACHE_MAX`] entries — once full a new entry
/// evicts an existing one.  Cleared on bundle import / CRUD writes via
/// [`AppState::clear_expand_cache`].
pub type LookupHandlerCache = Arc<RwLock<BoundedCache<String, Arc<serde_json::Value>>>>;

/// Maximum number of cached `$lookup` handler responses.
pub const LOOKUP_HANDLER_CACHE_MAX: usize = 16384;
/// Bytes the `$lookup` handler cache may retain.
pub const LOOKUP_HANDLER_CACHE_BUDGET_BYTES: usize = 64 * 1024 * 1024;

/// Shared application state injected into every Axum handler.
///
/// `B` is the concrete terminology backend (e.g., `SqliteTerminologyBackend`).
/// The backend is wrapped in `Arc` so it can be cheaply cloned across threads.
///
/// ## CRUD storage fields
///
/// Attach the persistence backend that shares the terminology database via
/// `with_resource_store` (SQLite) or `with_resource_store_pg` (PostgreSQL).
/// CRUD handlers use that store's transaction for both raw resources and
/// normalized terminology, so a failed write cannot leave them inconsistent.
#[derive(Clone)]
pub struct AppState<B: TerminologyBackend> {
    /// The backing terminology store.
    pub backend: Arc<B>,

    /// Raw FHIR resource store for versioned CRUD (SQLite path).
    #[cfg(feature = "sqlite")]
    pub resource_store: Option<Arc<SqliteBackend>>,

    /// Raw FHIR resource store for versioned CRUD (PostgreSQL path).
    #[cfg(feature = "postgres")]
    pub resource_store_pg: Option<Arc<PostgresBackend>>,

    /// Maximum number of codes allowed in a single `$expand` response.
    /// Requests that would exceed this limit receive `HtsError::ExpansionTooCostly`.
    /// Defaults to `3_500`; override with `HTS_MAX_EXPANSION_SIZE`.
    pub max_expansion_size: u32,

    /// Largest value the `X-TOO-COSTLY-THRESHOLD` header may set
    /// [`Self::max_expansion_size`] to for one request. Defaults to
    /// `100_000`; override with `HTS_MAX_EXPANSION_SIZE_CEILING`. Read it
    /// through [`Self::expansion_size_ceiling`], which never goes below
    /// [`Self::max_expansion_size`].
    pub max_expansion_size_ceiling: u32,

    /// Maximum size in bytes of the entries on one search page. A page that
    /// would exceed it ends early with a `next` link. Defaults to 10 MiB;
    /// override with `HTS_MAX_SEARCH_PAGE_BYTES`.
    pub max_search_page_bytes: usize,

    /// In-process LRU-style cache for `$expand` responses.
    ///
    /// Eliminates redundant backend work when the same expansion is requested
    /// repeatedly (e.g. by k6 virtual users running the same script).  Evicted
    /// by [`Self::clear_expand_cache`] after a bundle import and after every
    /// CRUD write.
    pub expand_cache: ExpandCache,

    /// Negative cache for `$expand` requests whose ValueSet was not found.
    ///
    /// Keyed on the URL plus the version and `date` the request pinned, so a
    /// miss answers only repeats of the same request. Those skip all backend
    /// queries and return 404 immediately, eliminating the 5+ SQLite
    /// round-trips a cold miss costs.  Cleared together with `expand_cache`
    /// after every terminology write.
    pub not_found_urls: NotFoundCache,

    /// Handler-level response cache for `POST /CodeSystem/$validate-code` (both
    /// the `_handler` and `get_*_handler` entry points share `process_validate_code`).
    /// See [`ValidateCodeHandlerCache`].
    pub cs_validate_code_handler_cache: ValidateCodeHandlerCache,

    /// Handler-level response cache for `POST /ValueSet/$validate-code`.
    /// See [`ValidateCodeHandlerCache`].
    pub vs_validate_code_handler_cache: ValidateCodeHandlerCache,

    /// Handler-level response cache for `POST /ValueSet/$expand` (and the
    /// matching GET handler) — sits above every `process_expand` pre-flight
    /// step so warm hits skip URL parse, `useSupplement` resolution,
    /// `tx-resource` collection, and the inner `expand_cache` rebuild.
    /// See [`ExpandHandlerCache`].
    pub expand_handler_cache: ExpandHandlerCache,

    /// Handler-level response cache for `POST /ValueSet/$expand` requests that
    /// carry an inline `valueSet` body (and possibly `tx-resource` fixture
    /// resources).  These requests are skipped by `expand_handler_cache`
    /// because its key serialiser bails on any param with a `resource` field
    /// (the bodies blow up the key length).  This cache uses a hashed digest
    /// of every inline resource body instead, so identical compose / fixture
    /// payloads collide on the same key across thousands of repeated k6
    /// iterations.  Same bound (`EXPAND_HANDLER_CACHE_MAX`) and same
    /// invalidation hook as the URL-keyed cache.
    pub inline_compose_handler_cache: ExpandHandlerCache,

    /// Handler-level response cache for `CodeSystem/$lookup` (both POST and
    /// GET handlers, type-level and instance-level — they all funnel through
    /// `process_lookup`).  See [`LookupHandlerCache`].
    pub lookup_handler_cache: LookupHandlerCache,

    /// Negative cache for `$lookup` requests that returned `NotFound`.
    ///
    /// Iter 7i — targets LK05 (PG ~50% of SQLite). The positive
    /// [`LookupHandlerCache`] populates only on `Ok(_)`, so each not-found
    /// request paid supplement-resolve + backend lookup + per-system
    /// language fetch + Parameters builder anyway. This map
    /// of canonical [`build_lookup_cache_key`] strings short-circuits ALL
    /// of that — same key space as the positive cache, no risk of
    /// stale-positive shadowing because the negative cache is only
    /// consulted after the positive miss.
    ///
    /// Cleared together with the positive caches on bundle import via
    /// [`AppState::clear_expand_cache`] — a newly-imported supplement
    /// might define a previously-unknown code.
    pub lookup_not_found_cache: NotFoundCache,

    /// Advanced by every [`AppState::clear_expand_cache`]; see [`CacheEpoch`].
    cache_epoch: Arc<AtomicU64>,

    /// Serialises concept-closure rebuilds started by `POST /import?finalize=true`.
    ///
    /// The rebuild runs as a detached task, so two finalize requests can
    /// overlap. On PostgreSQL both would see the same system as missing its
    /// closure and race on `concept_closure`'s primary key. Holding this lock
    /// means the second caller finds nothing left to rebuild.
    pub closure_rebuild_lock: Arc<tokio::sync::Mutex<()>>,

    /// How long `POST /import?finalize=true` waits for the closure rebuild
    /// before answering `202 Accepted` and letting it finish in the background.
    /// Must stay below the router's 30 s request timeout. See
    /// [`DEFAULT_IMPORT_FINALIZE_WAIT`].
    pub import_finalize_wait: Duration,

    /// Bounds how many `$closure` answers are built at once.
    closure_slots: RequestSlots,

    /// Bounds how many batches (`POST /`, `$batch-validate-code`) run at once.
    batch_slots: RequestSlots,

    /// Bounds how many requests that supply large code systems as
    /// `tx-resource` are answered at once ([`crate::backends::supplied`]).
    supplied_slots: RequestSlots,
}

/// Default for [`AppState::import_finalize_wait`]: comfortably inside the
/// 30 s `TimeoutLayer` in `server::create_app`, so a slow rebuild is reported
/// as pending instead of being cut off with a 408.
pub const DEFAULT_IMPORT_FINALIZE_WAIT: Duration = Duration::from_secs(20);

impl<B: TerminologyBackend> AppState<B> {
    /// Wrap `backend` in an `Arc` and return a ready-to-use state.
    pub fn new(backend: B) -> Self {
        Self {
            backend: Arc::new(backend),
            #[cfg(feature = "sqlite")]
            resource_store: None,
            #[cfg(feature = "postgres")]
            resource_store_pg: None,
            max_expansion_size: 10_000,
            max_expansion_size_ceiling: 100_000,
            max_search_page_bytes: crate::config::DEFAULT_MAX_SEARCH_PAGE_BYTES,
            expand_cache: Arc::new(RwLock::new(BoundedCache::new(
                EXPAND_CACHE_MAX,
                EXPAND_CACHE_BUDGET_BYTES,
            ))),
            not_found_urls: Arc::new(RwLock::new(BoundedCache::new(
                NOT_FOUND_CACHE_MAX,
                NOT_FOUND_CACHE_BUDGET_BYTES,
            ))),
            cs_validate_code_handler_cache: Arc::new(RwLock::new(BoundedCache::new(
                VALIDATE_CODE_HANDLER_CACHE_MAX,
                VALIDATE_CODE_HANDLER_CACHE_BUDGET_BYTES,
            ))),
            vs_validate_code_handler_cache: Arc::new(RwLock::new(BoundedCache::new(
                VALIDATE_CODE_HANDLER_CACHE_MAX,
                VALIDATE_CODE_HANDLER_CACHE_BUDGET_BYTES,
            ))),
            expand_handler_cache: Arc::new(RwLock::new(BoundedCache::new(
                EXPAND_HANDLER_CACHE_MAX,
                EXPAND_HANDLER_CACHE_BUDGET_BYTES,
            ))),
            inline_compose_handler_cache: Arc::new(RwLock::new(BoundedCache::new(
                EXPAND_HANDLER_CACHE_MAX,
                EXPAND_HANDLER_CACHE_BUDGET_BYTES,
            ))),
            lookup_handler_cache: Arc::new(RwLock::new(BoundedCache::new(
                LOOKUP_HANDLER_CACHE_MAX,
                LOOKUP_HANDLER_CACHE_BUDGET_BYTES,
            ))),
            lookup_not_found_cache: Arc::new(RwLock::new(BoundedCache::new(
                NOT_FOUND_CACHE_MAX,
                NOT_FOUND_CACHE_BUDGET_BYTES,
            ))),
            cache_epoch: Arc::new(AtomicU64::new(0)),
            closure_rebuild_lock: Arc::new(tokio::sync::Mutex::new(())),
            import_finalize_wait: DEFAULT_IMPORT_FINALIZE_WAIT,
            closure_slots: RequestSlots::new(
                CLOSURE_SLOTS,
                SLOT_WAIT,
                "Too many $closure requests are being answered; retry shortly",
            ),
            batch_slots: RequestSlots::new(
                BATCH_SLOTS,
                SLOT_WAIT,
                "Too many batch requests are being answered; retry shortly",
            )
            .with_waiters_per_slot(BATCH_WAITERS_PER_SLOT),
            supplied_slots: RequestSlots::new(
                crate::backends::supplied::MAX_LARGE_SUPPLIED_REQUESTS,
                SLOT_WAIT,
                "Too many requests that supply large code systems (tx-resource) are being \
                 answered; retry shortly",
            )
            .with_waiters_per_slot(BATCH_WAITERS_PER_SLOT),
        }
    }

    /// The state one request runs on when it is answered by `backend` in
    /// place of this state's backend: the backend of a request that supplies
    /// its own code systems ([`crate::backends::supplied::Overlay`]).
    ///
    /// The configuration, the stores and the request slots are this state's.
    /// The response caches are new and empty, and go when the request does:
    /// an answer computed from what one request supplied must never be
    /// served to another, and must not survive the request.
    pub(crate) fn for_request<O: TerminologyBackend>(&self, backend: O) -> AppState<O> {
        let mut state = AppState::new(backend);
        #[cfg(feature = "sqlite")]
        {
            state.resource_store = self.resource_store.clone();
        }
        #[cfg(feature = "postgres")]
        {
            state.resource_store_pg = self.resource_store_pg.clone();
        }
        state.max_expansion_size = self.max_expansion_size;
        state.max_expansion_size_ceiling = self.max_expansion_size_ceiling;
        state.max_search_page_bytes = self.max_search_page_bytes;
        state.closure_rebuild_lock = Arc::clone(&self.closure_rebuild_lock);
        state.import_finalize_wait = self.import_finalize_wait;
        state.closure_slots = self.closure_slots.clone();
        state.batch_slots = self.batch_slots.clone();
        state.supplied_slots = self.supplied_slots.clone();
        state
    }

    /// The slots of the requests that supply large code systems.
    pub(crate) fn supplied_slots(&self) -> &RequestSlots {
        &self.supplied_slots
    }

    /// Evict all cached `$expand` results and negative-cache entries, plus the
    /// per-AppState `$lookup` and `$validate-code` handler-response caches.
    ///
    /// Call this after any successful mutation of terminology content — bundle
    /// import and CRUD create/update/delete alike — so that expansions,
    /// lookups and validations reflecting the new data are recomputed on the
    /// next request.
    ///
    /// This is only the *handler* tier. The backend keeps its own per-instance
    /// memos, which a handler recomputation would otherwise read straight back;
    /// CRUD writes therefore go through
    /// `operations::crud::evict_caches_after_write`, which clears both tiers.
    /// See [`crate::traits::TerminologyCaches`].
    pub fn clear_expand_cache(&self) {
        // Advance the epoch before touching any cache, so a request that read
        // the store before this write cannot insert its response afterwards.
        self.cache_epoch.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut cache) = self.expand_cache.write() {
            cache.clear();
        }
        if let Ok(mut neg) = self.not_found_urls.write() {
            neg.clear();
        }
        if let Ok(mut cache) = self.cs_validate_code_handler_cache.write() {
            cache.clear();
        }
        if let Ok(mut cache) = self.vs_validate_code_handler_cache.write() {
            cache.clear();
        }
        if let Ok(mut cache) = self.expand_handler_cache.write() {
            cache.clear();
        }
        if let Ok(mut cache) = self.inline_compose_handler_cache.write() {
            cache.clear();
        }
        if let Ok(mut cache) = self.lookup_handler_cache.write() {
            cache.clear();
        }
        if let Ok(mut neg) = self.lookup_not_found_cache.write() {
            neg.clear();
        }
    }

    /// The current handler-cache epoch. Take it before reading the store and
    /// pass it to the cache insert; see [`CacheEpoch`].
    pub fn cache_epoch(&self) -> CacheEpoch {
        CacheEpoch {
            counter: Arc::clone(&self.cache_epoch),
            seen: self.cache_epoch.load(Ordering::SeqCst),
        }
    }

    /// Override the maximum expansion size (default: 10 000).
    pub fn with_max_expansion_size(mut self, limit: u32) -> Self {
        self.max_expansion_size = limit;
        self
    }

    /// Override the largest per-request expansion size the
    /// `X-TOO-COSTLY-THRESHOLD` header may ask for (default: 100 000).
    pub fn with_max_expansion_size_ceiling(mut self, ceiling: u32) -> Self {
        self.max_expansion_size_ceiling = ceiling;
        self
    }

    /// Override the byte budget of one search page (default: 10 MiB).
    pub fn with_max_search_page_bytes(mut self, bytes: usize) -> Self {
        self.max_search_page_bytes = bytes;
        self
    }

    /// The largest limit the `X-TOO-COSTLY-THRESHOLD` header may set for one
    /// request: [`Self::max_expansion_size_ceiling`], but never below
    /// [`Self::max_expansion_size`]. A ceiling configured under the default
    /// limit would otherwise turn a header asking for more codes into one
    /// that lowers the limit.
    pub fn expansion_size_ceiling(&self) -> u32 {
        self.max_expansion_size_ceiling.max(self.max_expansion_size)
    }

    /// Override [`Self::import_finalize_wait`].
    pub fn with_import_finalize_wait(mut self, wait: Duration) -> Self {
        self.import_finalize_wait = wait;
        self
    }

    /// Replaces the slots `$closure` answers are built in: `slots` of them
    /// at once, each request waiting up to `wait` for one before it is
    /// refused with [`HtsError::Busy`](crate::error::HtsError::Busy). The
    /// default is 8 slots and 5 s.
    pub fn with_closure_slots(mut self, slots: usize, wait: Duration) -> Self {
        self.closure_slots = self.closure_slots.resized(slots, wait);
        self
    }

    /// The slots `$closure` answers are built in.
    pub(crate) fn closure_slots(&self) -> &RequestSlots {
        &self.closure_slots
    }

    /// Replaces the slots `POST /` and `$batch-validate-code` run in, like
    /// [`Self::with_closure_slots`]. At most 4 requests for each slot wait at
    /// once; more are refused without waiting. The default is 16 slots and 5 s;
    /// [`create_app`](crate::server::create_app) sets `HTS_BATCH_SLOTS` of them.
    pub fn with_batch_slots(mut self, slots: usize, wait: Duration) -> Self {
        self.batch_slots = self.batch_slots.resized(slots, wait);
        self
    }

    /// The slots `POST /` and `$batch-validate-code` run in.
    pub(crate) fn batch_slots(&self) -> &RequestSlots {
        &self.batch_slots
    }

    /// Attach a `helios-persistence` SQLite backend for raw FHIR resource storage.
    #[cfg(feature = "sqlite")]
    pub fn with_resource_store(mut self, store: SqliteBackend) -> Self {
        self.resource_store = Some(Arc::new(store));
        self
    }

    /// Attach a `helios-persistence` PostgreSQL backend for raw FHIR resource storage.
    #[cfg(feature = "postgres")]
    pub fn with_resource_store_pg(mut self, store: PostgresBackend) -> Self {
        self.resource_store_pg = Some(Arc::new(store));
        self
    }

    /// Access the terminology backend directly (avoids cloning the `Arc`).
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Return the active history store, using the same backend priority as CRUD.
    pub fn active_versioned_resource_store(&self) -> Option<Arc<dyn VersionedStorage>> {
        #[cfg(feature = "sqlite")]
        if let Some(ref store) = self.resource_store {
            return Some(Arc::clone(store) as Arc<dyn VersionedStorage>);
        }
        #[cfg(feature = "postgres")]
        if let Some(ref store) = self.resource_store_pg {
            return Some(Arc::clone(store) as Arc<dyn VersionedStorage>);
        }
        None
    }

    /// Return the active raw FHIR resource store, if any.
    ///
    /// Checks the SQLite store first (backward compat), then the PostgreSQL store.
    pub fn active_resource_store(&self) -> Option<Arc<dyn ResourceStorage>> {
        #[cfg(feature = "sqlite")]
        if let Some(ref s) = self.resource_store {
            return Some(Arc::clone(s) as Arc<dyn ResourceStorage>);
        }
        #[cfg(feature = "postgres")]
        if let Some(ref s) = self.resource_store_pg {
            return Some(Arc::clone(s) as Arc<dyn ResourceStorage>);
        }
        None
    }
}

#[cfg(test)]
mod bounded_cache_tests {
    use super::*;

    fn bytes(n: usize) -> Bytes {
        Bytes::from(vec![b'x'; n])
    }

    #[test]
    fn a_new_key_over_the_budget_evicts_until_it_fits() {
        let mut cache: BoundedCache<String, Bytes> = BoundedCache::new(100, 1_000);
        assert!(cache.insert("a".into(), bytes(400)));
        assert!(cache.insert("b".into(), bytes(400)));
        assert_eq!(cache.bytes(), 802);

        assert!(cache.insert("c".into(), bytes(400)), "makes room");
        assert_eq!(cache.get("c").map(Bytes::len), Some(400));
        assert_eq!(cache.len(), 2, "one of the two earlier entries left");
        assert_eq!(cache.bytes(), 802);

        assert!(cache.insert("d".into(), bytes(900)), "evicts both");
        assert_eq!(cache.len(), 1);
        assert!(cache.get("d").is_some());
        assert_eq!(cache.bytes(), 901);

        assert!(
            cache.insert("e".into(), bytes(50)),
            "a smaller entry fits beside it"
        );
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.bytes(), 952);
    }

    #[test]
    fn an_entry_larger_than_the_budget_is_refused_and_evicts_nothing() {
        let mut cache: BoundedCache<String, Bytes> = BoundedCache::new(100, 1_000);
        assert!(cache.insert("a".into(), bytes(400)));
        assert!(!cache.insert("big".into(), bytes(1_000)));
        assert!(cache.get("a").is_some());
        assert_eq!((cache.len(), cache.bytes()), (1, 401));
    }

    #[test]
    fn a_full_cache_keeps_admitting_new_keys() {
        let max = 8;
        let mut cache: BoundedCache<String, Bytes> = BoundedCache::new(max, usize::MAX);
        for i in 0..max * 10 {
            let key = format!("throwaway-{i:04}");
            assert!(cache.insert(key.clone(), bytes(3)), "admitted when full");
            assert!(cache.get(key.as_str()).is_some());
            assert!(cache.len() <= max);
            assert_eq!(cache.bytes(), cache.len() * (key.len() + 3));
        }
        assert_eq!(cache.len(), max);

        assert!(cache.insert("wanted".into(), bytes(3)));
        assert!(cache.get("wanted").is_some());
    }

    /// A burst of throwaway keys several times the entry limit must not
    /// leave the cache holding only those keys: the keys requested once the
    /// burst is over have to be served from the cache again. Picking the
    /// first entry the map iterates as the victim fails this, because each
    /// new key is then the next one evicted.
    #[test]
    fn a_workload_is_cached_again_after_a_flood_of_throwaway_keys() {
        for max in [EXPAND_CACHE_MAX, LOOKUP_HANDLER_CACHE_MAX] {
            let mut cache: BoundedCache<String, Bytes> = BoundedCache::new(max, usize::MAX);
            for i in 0..max * 8 {
                cache.insert(format!("throwaway-{i}"), bytes(1));
            }
            assert_eq!(cache.len(), max);

            let wanted: Vec<String> = (0..100).map(|i| format!("wanted-{i}")).collect();
            let (mut hits, mut asked) = (0, 0);
            for round in 0..20 {
                for key in &wanted {
                    if round >= 10 {
                        asked += 1;
                        if cache.get(key.as_str()).is_some() {
                            hits += 1;
                        }
                    }
                    cache.insert(key.clone(), bytes(1));
                }
            }
            assert_eq!(cache.len(), max);
            // Each miss evicts one of `max` entries at random, so a wanted
            // key is rarely the victim; the first-iterated policy scores 0.
            assert!(
                hits * 10 >= asked * 9,
                "max={max}: {hits} of {asked} repeat requests were cached"
            );
        }
    }

    /// Eviction is not biased towards the entries stored last.
    #[test]
    fn eviction_spares_no_fixed_set_of_entries() {
        let max = 64;
        let mut cache: BoundedCache<String, Bytes> = BoundedCache::new(max, usize::MAX);
        for i in 0..max {
            cache.insert(format!("first-{i}"), bytes(1));
        }
        for i in 0..max * 20 {
            cache.insert(format!("later-{i}"), bytes(1));
        }
        let survivors = (0..max)
            .filter(|i| cache.get(format!("first-{i}").as_str()).is_some())
            .count();
        assert_eq!(survivors, 0, "the first entries are all displaced in time");
        assert_eq!((cache.len(), cache.bytes()), (max, cache_bytes(&cache)));
    }

    /// Large values sit behind a shared lock: leaving the cache must neither
    /// measure one again nor free it there.
    #[test]
    fn evicted_entries_are_handed_back_unmeasured() {
        struct Measured(Arc<AtomicU64>);
        impl CacheCost for Measured {
            fn cache_cost(&self) -> usize {
                self.0.fetch_add(1, Ordering::SeqCst);
                10
            }
        }
        let measured = Arc::new(AtomicU64::new(0));
        let mut cache = BoundedCache::<String, _>::new(10, 25);
        for key in ["a", "b"] {
            let (kept, evicted) = cache.insert_measured(key.into(), Measured(measured.clone()), 10);
            assert!(kept && evicted.is_empty());
        }
        let (kept, evicted) = cache.insert_measured("c".into(), Measured(measured.clone()), 10);
        assert!(kept);
        assert_eq!((evicted.len(), cache.len(), cache.bytes()), (1, 2, 22));
        assert_eq!(measured.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_cache_can_set_its_own_value_limit() {
        let large = || Bytes::from(vec![b'x'; CACHE_MAX_VALUE_BYTES + 1]);
        let cache = || BoundedCache::<String, Bytes>::new(10, usize::MAX);
        assert!(!cache().insert("k".into(), large()));
        let mut wider = cache().with_max_value_bytes(CACHE_MAX_VALUE_BYTES + 1);
        assert!(wider.insert("k".into(), large()));
    }

    fn cache_bytes(cache: &BoundedCache<String, Bytes>) -> usize {
        cache.map.iter().map(|(k, v)| k.len() + v.0.len()).sum()
    }

    #[test]
    fn a_cache_with_no_room_stores_nothing() {
        let mut cache: BoundedCache<String, Bytes> = BoundedCache::new(0, usize::MAX);
        assert!(!cache.insert("a".into(), bytes(1)));
        assert!(cache.is_empty());
    }

    #[test]
    fn an_existing_key_keeps_its_value_and_is_not_charged_twice() {
        let mut cache: BoundedCache<String, Bytes> = BoundedCache::new(100, 1_000);
        assert!(cache.insert("a".into(), bytes(10)));
        assert!(cache.insert("a".into(), bytes(900)));
        assert_eq!(cache.get("a").map(Bytes::len), Some(10));
        assert_eq!(cache.bytes(), 11);
    }

    #[test]
    fn oversized_keys_and_values_are_never_stored() {
        let mut cache: BoundedCache<String, Bytes> = BoundedCache::new(100, usize::MAX);
        let long_key = "k".repeat(CACHE_MAX_KEY_BYTES + 1);
        assert!(!cache.insert(long_key, bytes(1)));
        assert!(!cache.insert("v".into(), bytes(CACHE_MAX_VALUE_BYTES + 1)));
        assert!(cache.is_empty());
    }

    #[test]
    fn the_entry_limit_still_applies_and_clear_resets_the_charge() {
        let mut cache: BoundedCache<String, Bytes> = BoundedCache::new(2, usize::MAX);
        assert!(cache.insert("a".into(), bytes(1)));
        assert!(cache.insert("b".into(), bytes(1)));
        assert!(cache.insert("c".into(), bytes(1)));
        assert_eq!((cache.len(), cache.bytes()), (2, 4));
        cache.clear();
        assert_eq!((cache.len(), cache.bytes()), (0, 0));
        assert!(cache.insert("c".into(), bytes(1)));
    }

    #[test]
    fn json_values_are_charged_by_their_content() {
        let small: Arc<serde_json::Value> = Arc::new(serde_json::json!({"a": 1}));
        let large: Arc<serde_json::Value> =
            Arc::new(serde_json::json!({"a": "x".repeat(10_000), "b": [1, 2, 3]}));
        assert!(small.cache_cost() < 64);
        assert!(large.cache_cost() > 10_000);
    }
}

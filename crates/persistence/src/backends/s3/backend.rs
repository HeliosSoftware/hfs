//! AWS S3 backend — struct definition, capability matrix, and Backend trait
//! implementation.
use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use async_trait::async_trait;
use helios_fhir::FhirVersion;
use parking_lot::RwLock;

use crate::core::{Backend, BackendCapability, BackendKind};
use crate::error::{
    BackendError, OBJECT_STORE_ACCESS_TEXT, OBJECT_STORE_BUCKET_TEXT, OBJECT_STORE_CONFLICT_TEXT,
    OBJECT_STORE_THROTTLED_TEXT, OBJECT_STORE_UNAVAILABLE_TEXT, StorageError, StorageResult,
    s3_unavailable,
};
use crate::search::{SearchParameterDefinition, TenantSearchRegistries};
use crate::tenant::{TenantContext, TenantId};

use super::client::{AwsS3Client, AwsS3ClientOptions, S3Api, S3ClientError};
use super::config::{S3BackendConfig, S3TenancyMode};
use super::keyspace::{KeyspaceLayout, ResourceKeyspace, S3Keyspace};

/// Sync in-memory cache of each tenant's stored (POSTed) active SearchParameter
/// definitions, keyed by tenant id. S3 has no query capability of its own for
/// "every SearchParameter for tenant X" the way a database does, and the
/// per-tenant registry loader must be sync anyway, so the async reload paths
/// (SearchParameter writes, startup, TTL refresh — see `reload_stored_cache*`
/// in `storage.rs`) populate this map by scanning S3 and the loader reads it.
pub(crate) type StoredByTenant = Arc<RwLock<HashMap<String, Vec<SearchParameterDefinition>>>>;

/// AWS S3 backend for object-storage persistence.
#[derive(Clone)]
pub struct S3Backend {
    pub(crate) config: S3BackendConfig,
    /// FHIR version used by the in-process SQL-on-FHIR runner.
    pub(crate) fhir_version: FhirVersion,
    pub(crate) client: Arc<dyn S3Api>,
    /// Per-tenant search parameter registries (shared base + per-tenant
    /// overlay). The base starts empty here — S3 has no `data_dir` and does
    /// not load embedded/spec params during construction, so a composite's
    /// starter function (e.g. `start_s3_elasticsearch`) populates
    /// `tenant_registries().base()` after construction, the same way the
    /// registry used to be built standalone. What S3 *does* own is the
    /// real per-tenant overlay: a stored (POSTed) SearchParameter now takes
    /// effect immediately via the write hooks in `storage.rs` (#787), instead
    /// of never applying at all (the previous `base_only()` registry's loader
    /// unconditionally returned an empty overlay for every tenant).
    pub(crate) registries: Arc<TenantSearchRegistries>,
    /// Sync cache of each tenant's stored params, read by the registry loader.
    pub(crate) stored_by_tenant: StoredByTenant,
    /// ETags of `current.json` objects a scan found to be delete tombstones,
    /// keyed by bucket and object key. A later scan skips the GET of an object
    /// whose listed ETag still matches, so the cost of scanning a type is the
    /// LIST plus its live objects rather than every delete the type has ever
    /// seen. A rewrite changes the ETag and forces a fresh read.
    pub(crate) tombstone_etags: Arc<RwLock<HashMap<(String, String), String>>>,
    /// Resolved [`KeyspaceLayout`] per tenant location, keyed by bucket and the
    /// tenant's marker key (which is unique per bucket + tenant prefix). Only
    /// settled layouts are cached; an empty tenant read under a `V2` default is
    /// answered `V2` without being remembered, so a later write stamps it.
    pub(crate) layouts: Arc<RwLock<HashMap<(String, String), KeyspaceLayout>>>,
    /// The backend-wide read limit (`HFS_S3_SCAN_CONCURRENCY`, #2063): one
    /// permit per `GetObject` a read fan-out has in flight. Shared by every
    /// clone, so concurrent scans split one budget instead of each fanning out
    /// on its own. See [`S3Backend::get_json_object_limited`].
    pub(crate) scan_limit: Arc<tokio::sync::Semaphore>,
}

/// Upper bound on remembered tombstones; past it scans simply read them.
pub(crate) const TOMBSTONE_CACHE_CAP: usize = 200_000;

impl std::fmt::Debug for S3Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Backend")
            .field("config", &self.config)
            .field("fhir_version", &self.fhir_version)
            .finish_non_exhaustive()
    }
}

/// Opaque connection handle for the S3 backend.
///
/// S3 is stateless from the client's perspective — there is no persistent TCP
/// connection to acquire per-request. This marker type satisfies the `Backend`
/// trait's associated `Connection` type without holding any resources.
#[derive(Debug)]
pub struct S3Connection;

/// Resolved bucket name and key hierarchy for a single tenant.
///
/// Computed once per storage operation from the `TenantContext` and the
/// backend configuration, then passed through the call stack within that
/// operation.
#[derive(Debug, Clone)]
pub(crate) struct TenantLocation {
    /// S3 bucket that holds this tenant's data.
    pub bucket: String,
    /// Keyspace builder scoped to this tenant's prefix hierarchy.
    pub keyspace: S3Keyspace,
}

/// A tenant's bucket and layout-resolved resource/history keys.
///
/// Unlike [`TenantLocation`], this can only be obtained from
/// [`S3Backend::resource_location`] or
/// [`S3Backend::resource_location_for_write`], so building a resource or
/// history key without having resolved the tenant's layout does not compile.
#[derive(Debug, Clone)]
pub(crate) struct ResourceLocation {
    /// S3 bucket that holds this tenant's data.
    pub bucket: String,
    /// Resource and history key builder bound to the tenant's layout.
    pub keyspace: ResourceKeyspace,
}

impl S3Backend {
    /// The capabilities S3 declares regardless of how tenants are placed.
    ///
    /// Deliberately excludes every tenant-placement variant — those depend on
    /// the configured [`S3TenancyMode`] and are added by
    /// [`declared_capabilities_for`](Self::declared_capabilities_for).
    fn base_capabilities() -> Vec<BackendCapability> {
        vec![
            BackendCapability::Crud,
            BackendCapability::Versioning,
            BackendCapability::InstanceHistory,
            BackendCapability::TypeHistory,
            BackendCapability::SystemHistory,
            BackendCapability::OptimisticLocking,
            BackendCapability::CursorPagination,
            BackendCapability::BulkExport,
            BackendCapability::BulkSubmitIngest,
            BackendCapability::ConditionalCreate,
        ]
    }

    /// The capabilities an S3 backend configured with `mode` declares.
    ///
    /// Kept independent of client construction so reporting and tests do not
    /// need AWS SDK initialization — the reason the previous no-argument
    /// `declared_capabilities()` existed. It takes the mode because, unlike
    /// every other backend in this crate, S3's tenant-placement topology is a
    /// property of the *instance*, not of the backend type:
    ///
    /// | Mode | Placement | Declares |
    /// |---|---|---|
    /// | [`S3TenancyMode::PrefixPerTenant`] | one shared bucket, tenant-scoped key prefixes | `SharedSchema` |
    /// | [`S3TenancyMode::BucketPerTenant`] | a dedicated bucket per tenant | `DatabasePerTenant` |
    ///
    /// Exactly one tenancy variant is declared, per the mutual-exclusivity rule
    /// on [`BackendCapability`]. `BucketPerTenant` does **not** additionally
    /// declare `SharedSchema` when `default_system_bucket` is set: whether
    /// cross-tenant state is storable is a different axis, answered by
    /// [`supports_user_settings`](Self::supports_user_settings) and
    /// `ResourceStorage::supports_tenant_registry`.
    ///
    /// `BulkSubmitRestWorker` rides that same axis and so is *also* mode
    /// dependent: the `$bulk-submit` worker's claim queue and poll-token index
    /// span tenants (see [`crate::backends::s3::submit_worker`]), which
    /// bucket-per-tenant with no `default_system_bucket` has nowhere to keep.
    /// Synchronous ingestion (`BulkSubmitIngest`) is tenant-scoped throughout
    /// and stays in [`base_capabilities`](Self::base_capabilities).
    ///
    /// The `match` is exhaustive without a wildcard arm on purpose, so adding a
    /// third `S3TenancyMode` is a compile error here rather than a silently
    /// stale claim.
    pub fn declared_capabilities_for(mode: &S3TenancyMode) -> Vec<BackendCapability> {
        let (tenancy, cross_tenant_state) = match mode {
            S3TenancyMode::PrefixPerTenant { .. } => (BackendCapability::SharedSchema, true),
            S3TenancyMode::BucketPerTenant {
                default_system_bucket,
                ..
            } => (
                BackendCapability::DatabasePerTenant,
                default_system_bucket.is_some(),
            ),
        };

        let mut capabilities = Self::base_capabilities();
        capabilities.push(tenancy);
        if cross_tenant_state {
            capabilities.push(BackendCapability::BulkSubmitRestWorker);
        }
        capabilities
    }

    /// Builds a fresh, empty-base per-tenant registry container and its
    /// backing stored-param cache. Shared by every constructor.
    fn new_registries() -> (Arc<TenantSearchRegistries>, StoredByTenant) {
        let stored_by_tenant: StoredByTenant = Arc::new(RwLock::new(HashMap::new()));
        let loader_cache = stored_by_tenant.clone();
        let registries = Arc::new(TenantSearchRegistries::new(Arc::new(
            move |tenant_id: &str| {
                // A HashMap lookup cannot fail the way a live query can — a
                // missing entry legitimately means "no stored params yet",
                // not "load failed" — so this always reports success (#787).
                Some(
                    loader_cache
                        .read()
                        .get(tenant_id)
                        .cloned()
                        .unwrap_or_default(),
                )
            },
        )));
        (registries, stored_by_tenant)
    }

    /// The per-tenant registry container. Its base is empty until a composite
    /// starter populates it (see the field doc on [`S3Backend::registries`]);
    /// shared with a co-located Elasticsearch backend via
    /// `ElasticsearchBackend::with_shared_registry`.
    pub fn tenant_registries(&self) -> &Arc<TenantSearchRegistries> {
        &self.registries
    }

    /// Sets the server's FHIR version for stored-data SQL-on-FHIR runs.
    /// Constructors use the first enabled version until explicitly configured.
    pub fn with_fhir_version(mut self, fhir_version: FhirVersion) -> Self {
        self.fhir_version = fhir_version;
        self
    }

    /// Creates a new S3 backend using AWS standard credential provider chain.
    pub fn new(config: S3BackendConfig) -> StorageResult<Self> {
        Self::from_env(config)
    }

    /// Creates a new S3 backend using environment/provider chain credentials.
    ///
    /// The region is resolved in priority order: `config.region`, then the
    /// `AWS_REGION` environment variable, then the standard AWS SDK provider
    /// chain (shared config file, EC2 instance metadata, etc.).
    ///
    /// If `validate_buckets_on_startup` is set, every configured bucket is
    /// verified with a `HeadBucket` call before this function returns.
    pub fn from_env(config: S3BackendConfig) -> StorageResult<Self> {
        block_on(Self::from_env_async(config))?
    }

    /// Async constructor for S3 backend using environment/provider chain credentials.
    pub async fn from_env_async(mut config: S3BackendConfig) -> StorageResult<Self> {
        config.validate()?;

        if config.region.is_none() {
            config.region = std::env::var("AWS_REGION").ok();
        }

        apply_s3_compatible_endpoint_defaults(&mut config);

        let sdk_config = AwsS3Client::load_sdk_config(config.region.as_deref()).await;
        let endpoint_url = config
            .endpoint_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_string);

        let client = Arc::new(AwsS3Client::from_sdk_config_with_options(
            &sdk_config,
            AwsS3ClientOptions {
                endpoint_url,
                force_path_style: config.force_path_style,
            },
        ));

        let (registries, stored_by_tenant) = Self::new_registries();
        // Built before the literal: `config` is moved into its first field.
        let scan_limit = Arc::new(tokio::sync::Semaphore::new(config.scan_concurrency));
        let backend = Self {
            config,
            fhir_version: FhirVersion::default_enabled(),
            client,
            registries,
            stored_by_tenant,
            tombstone_etags: Arc::default(),
            layouts: Arc::default(),
            scan_limit,
        };

        if backend.config.validate_buckets_on_startup {
            backend.validate_buckets_at_startup().await?;
        }

        Ok(backend)
    }
    /// Creates a backend with an injected `S3Api` implementation.
    ///
    /// Intended exclusively for unit tests that supply a mock client.
    /// Not compiled into non-test builds.
    #[cfg(test)]
    pub(crate) fn with_client(
        config: S3BackendConfig,
        client: Arc<dyn S3Api>,
    ) -> StorageResult<Self> {
        config.validate()?;
        let (registries, stored_by_tenant) = Self::new_registries();
        let scan_limit = Arc::new(tokio::sync::Semaphore::new(config.scan_concurrency));
        Ok(Self {
            config,
            fhir_version: FhirVersion::default_enabled(),
            client,
            registries,
            stored_by_tenant,
            tombstone_etags: Arc::default(),
            layouts: Arc::default(),
            scan_limit,
        })
    }

    /// Verifies that every bucket referenced in the configuration exists and
    /// is accessible to the current credentials.
    ///
    /// Issues a `HeadBucket` request for each distinct bucket. Returns the
    /// first error encountered; does not attempt to create missing buckets.
    pub(crate) async fn validate_buckets(&self) -> StorageResult<()> {
        for bucket in self.config.configured_buckets() {
            self.client
                .head_bucket(&bucket)
                .await
                .map_err(|e| self.map_client_error(e))?;
        }
        Ok(())
    }

    /// [`Self::validate_buckets`] for the constructor: the same `HeadBucket`
    /// per configured bucket, with the bucket and the client's detail kept in
    /// the error.
    ///
    /// A constructor failure is the process's exit message, read by the
    /// operator and never served to a client, and it must name its cause
    /// whatever the log level: [`Self::map_client_error`] leaves the detail to
    /// a `warn` line that `HFS_LOG_LEVEL=error` drops.
    async fn validate_buckets_at_startup(&self) -> StorageResult<()> {
        for bucket in self.config.configured_buckets() {
            self.client
                .head_bucket(&bucket)
                .await
                .map_err(|e| Self::startup_error(&bucket, e))?;
        }
        Ok(())
    }

    /// The error [`Self::validate_buckets_at_startup`] reports for `bucket`.
    pub(crate) fn startup_error(bucket: &str, error: S3ClientError) -> StorageError {
        let detail = match error {
            S3ClientError::NotFound => "not found".to_string(),
            S3ClientError::PreconditionFailed => "precondition failed".to_string(),
            S3ClientError::BucketNotFound(detail)
            | S3ClientError::ConditionalConflict(detail)
            | S3ClientError::Throttled(detail)
            | S3ClientError::Unavailable(detail)
            | S3ClientError::AccessDenied(detail)
            | S3ClientError::InvalidInput(detail)
            | S3ClientError::Internal(detail) => detail,
        };
        StorageError::Backend(BackendError::Unavailable {
            backend_name: "s3".to_string(),
            message: format!("bucket {bucket} failed its startup check: {detail}"),
        })
    }

    /// Resolves the bucket and keyspace for the given tenant.
    ///
    /// In `PrefixPerTenant` mode all tenants share one bucket and are separated
    /// by a key prefix derived from the tenant ID. In `BucketPerTenant` mode
    /// each tenant maps to a dedicated bucket looked up from the config map.
    ///
    /// Returns [`TenantError::UnmappedTenant`](crate::error::TenantError::UnmappedTenant)
    /// if the tenant has no bucket assignment in the `BucketPerTenant` mapping
    /// (only `__system__` falls back, to `default_system_bucket`).
    pub(crate) fn tenant_location(&self, tenant: &TenantContext) -> StorageResult<TenantLocation> {
        let global_prefix = self.global_prefix();

        match &self.config.tenancy_mode {
            S3TenancyMode::PrefixPerTenant { bucket } => Ok(TenantLocation {
                bucket: bucket.clone(),
                keyspace: S3Keyspace::new(global_prefix)
                    .with_tenant_prefix(tenant.tenant_id().as_str()),
            }),
            S3TenancyMode::BucketPerTenant {
                tenant_bucket_map,
                default_system_bucket,
            } => {
                let tenant_id = tenant.tenant_id().as_str();
                let bucket = tenant_bucket_map
                    .get(tenant_id)
                    .cloned()
                    .or_else(|| {
                        if tenant.tenant_id().is_system() {
                            default_system_bucket.clone()
                        } else {
                            None
                        }
                    })
                    .ok_or_else(|| Self::unmapped_tenant(tenant_id))?;

                Ok(TenantLocation {
                    bucket,
                    keyspace: S3Keyspace::new(global_prefix),
                })
            }
        }
    }

    /// Resolves the tenant's location together with its keyspace layout, for
    /// reads and sweeps. Never writes: a tenant with no marker and no data is
    /// reported under the configured default layout without stamping it.
    pub(crate) async fn resource_location(
        &self,
        tenant: &TenantContext,
    ) -> StorageResult<ResourceLocation> {
        self.resolve_resource_location(tenant, false).await
    }

    /// Like [`resource_location`](Self::resource_location), but an empty tenant
    /// with no marker is stamped with the configured default layout (a
    /// conditional `If-None-Match: *` PUT; a lost race adopts the winner's).
    pub(crate) async fn resource_location_for_write(
        &self,
        tenant: &TenantContext,
    ) -> StorageResult<ResourceLocation> {
        self.resolve_resource_location(tenant, true).await
    }

    async fn resolve_resource_location(
        &self,
        tenant: &TenantContext,
        for_write: bool,
    ) -> StorageResult<ResourceLocation> {
        let location = self.tenant_location(tenant)?;
        let layout = self.resolve_layout(&location, for_write).await?;
        Ok(ResourceLocation {
            bucket: location.bucket,
            keyspace: location.keyspace.with_layout(layout),
        })
    }

    /// Settles a tenant location's layout.
    ///
    /// 1. Cached → done.
    /// 2. Marker present → its layout (an unknown version is an error, never a
    ///    guess).
    /// 3. Marker absent, default `V1` → `V1`, nothing written or probed.
    /// 4. Marker absent, default `V2` → a tenant holding any object under
    ///    `resources/` or `history/` is a legacy `V1` tenant; an empty one is
    ///    `V2`, stamped only when `for_write`.
    async fn resolve_layout(
        &self,
        location: &TenantLocation,
        for_write: bool,
    ) -> StorageResult<KeyspaceLayout> {
        let marker_key = location.keyspace.layout_marker_key();
        let cache_key = (location.bucket.clone(), marker_key.clone());
        if let Some(layout) = self.layouts.read().get(&cache_key).copied() {
            return Ok(layout);
        }

        if let Some(layout) = self
            .read_layout_marker(&location.bucket, &marker_key)
            .await?
        {
            self.layouts.write().insert(cache_key, layout);
            return Ok(layout);
        }

        let default = self.config.default_keyspace_layout;
        if default == KeyspaceLayout::V1 {
            self.layouts.write().insert(cache_key, KeyspaceLayout::V1);
            return Ok(KeyspaceLayout::V1);
        }

        let occupied = self
            .prefix_has_objects(&location.bucket, &location.keyspace.resources_prefix())
            .await?
            || self
                .prefix_has_objects(&location.bucket, &location.keyspace.history_root_prefix())
                .await?;
        if occupied {
            self.layouts.write().insert(cache_key, KeyspaceLayout::V1);
            return Ok(KeyspaceLayout::V1);
        }
        if !for_write {
            return Ok(default);
        }

        let layout = match self
            .client
            .put_object(
                &location.bucket,
                &marker_key,
                default.marker_body(),
                Some("application/json"),
                None,
                Some("*"),
            )
            .await
        {
            Ok(_) => default,
            // Lost the create race (412), or the store reported a conflicting
            // concurrent create (409): adopt whatever the winner stamped.
            Err(put_error) => match self
                .read_layout_marker(&location.bucket, &marker_key)
                .await?
            {
                Some(winner) => winner,
                None => return Err(self.map_client_error(put_error)),
            },
        };
        self.layouts.write().insert(cache_key, layout);
        Ok(layout)
    }

    /// Reads the marker object; `Ok(None)` when absent.
    async fn read_layout_marker(
        &self,
        bucket: &str,
        key: &str,
    ) -> StorageResult<Option<KeyspaceLayout>> {
        let Some(object) = self
            .client
            .get_object(bucket, key)
            .await
            .map_err(|e| self.map_client_error(e))?
        else {
            return Ok(None);
        };
        KeyspaceLayout::from_marker_body(&object.bytes)
            .map(Some)
            .ok_or_else(|| {
                StorageError::Backend(BackendError::Internal {
                    backend_name: "s3".to_string(),
                    message: format!(
                        "unrecognised keyspace layout marker at s3://{bucket}/{key}; \
                         refusing to guess the layout"
                    ),
                    source: None,
                })
            })
    }

    /// Whether any object exists under `prefix`: `MaxKeys=1` listings that
    /// follow continuation tokens, since a page can be empty yet truncated.
    async fn prefix_has_objects(&self, bucket: &str, prefix: &str) -> StorageResult<bool> {
        let mut token: Option<String> = None;
        loop {
            let page = self
                .client
                .list_objects(bucket, prefix, token.as_deref(), Some(1))
                .await
                .map_err(|e| self.map_client_error(e))?;
            if !page.items.is_empty() {
                return Ok(true);
            }
            match page.next_continuation_token {
                None => return Ok(false),
                Some(next) if token.as_deref() == Some(next.as_str()) => {
                    return Err(StorageError::Backend(BackendError::Internal {
                        backend_name: "s3".to_string(),
                        message: format!("S3 repeated the continuation token listing {prefix}"),
                        source: None,
                    }));
                }
                Some(next) => token = Some(next),
            }
        }
    }

    /// The error for a tenant this configuration has no bucket for.
    pub(crate) fn unmapped_tenant(tenant_id: &str) -> StorageError {
        StorageError::Tenant(crate::error::TenantError::UnmappedTenant {
            tenant_id: TenantId::new(tenant_id),
        })
    }

    /// In `BucketPerTenant` mode, rejects a tenant that is absent from the
    /// tenant→bucket map; a no-op in `PrefixPerTenant` mode, where every tenant
    /// has a prefix.
    ///
    /// `register_tenant` calls this so the registry cannot hold a tenant whose
    /// every request would then fail with the same error: the map is the
    /// provisioning in this mode, and the registry only mirrors it. The system
    /// tenant never reaches here (`ensure_canonical_tenant_id` refuses reserved
    /// ids first), so its `default_system_bucket` fallback is not consulted.
    pub(crate) fn ensure_tenant_mapped(&self, tenant_id: &str) -> StorageResult<()> {
        if let S3TenancyMode::BucketPerTenant {
            tenant_bucket_map, ..
        } = &self.config.tenancy_mode
            && !tenant_bucket_map.contains_key(tenant_id)
        {
            return Err(Self::unmapped_tenant(tenant_id));
        }
        Ok(())
    }

    /// Tenants this configuration names statically: the keys of the
    /// `BucketPerTenant` map, in sorted order. Empty in `PrefixPerTenant` mode,
    /// where tenants are discovered from the bucket rather than configured.
    ///
    /// A binary that builds the map from its environment uses this to provision
    /// (register and seed) the mapped tenants at startup, so the map is the one
    /// place an operator declares a tenant.
    pub fn mapped_tenants(&self) -> Vec<String> {
        match &self.config.tenancy_mode {
            S3TenancyMode::PrefixPerTenant { .. } => Vec::new(),
            S3TenancyMode::BucketPerTenant {
                tenant_bucket_map, ..
            } => {
                let mut ids: Vec<String> = tenant_bucket_map.keys().cloned().collect();
                ids.sort();
                ids
            }
        }
    }

    /// Returns the configured global key prefix, with surrounding slashes
    /// stripped and an empty prefix normalised to `None`.
    pub(crate) fn global_prefix(&self) -> Option<String> {
        self.config
            .prefix
            .as_ref()
            .map(|p| p.trim_matches('/').to_string())
            .filter(|p| !p.is_empty())
    }

    /// Resolves the bucket and (un-tenanted) keyspace for state that spans
    /// tenants — the tenant registry and the per-user settings store.
    ///
    /// Such state lives outside any tenant prefix: in `PrefixPerTenant` mode it
    /// sits under `[prefix/]` in the shared bucket, alongside the per-tenant
    /// directories; in `BucketPerTenant` mode there is no single natural bucket,
    /// so the tenant-independent `default_system_bucket` is used. Returns `None`
    /// when no such location exists (bucket-per-tenant without a system bucket),
    /// in which case cross-tenant state cannot be stored at all.
    ///
    /// Note the keyspace is deliberately *not* passed through
    /// [`with_tenant_prefix`](S3Keyspace::with_tenant_prefix): callers own the
    /// segment that distinguishes their namespace.
    pub(crate) fn shared_location(&self) -> Option<TenantLocation> {
        let bucket = match &self.config.tenancy_mode {
            S3TenancyMode::PrefixPerTenant { bucket } => bucket.clone(),
            S3TenancyMode::BucketPerTenant {
                default_system_bucket,
                ..
            } => default_system_bucket.clone()?,
        };
        Some(TenantLocation {
            bucket,
            keyspace: S3Keyspace::new(self.global_prefix()),
        })
    }

    /// Resolves the bucket and keyspace holding the tenant registry, which spans
    /// tenants and so lives under `[prefix/]tenants/`. `None` means the registry
    /// is unsupported for this configuration.
    pub(crate) fn registry_location(&self) -> Option<TenantLocation> {
        self.shared_location()
    }

    /// Whether this configuration can host the per-user settings store.
    ///
    /// False only in bucket-per-tenant mode with no `default_system_bucket`,
    /// where there is nowhere tenant-independent to keep a user-global document.
    /// Callers should wire the store only when this holds, so an operator on such
    /// a configuration gets the explained `501 Not Implemented` from
    /// `/_user/settings` rather than a `500` on every request. Mirrors
    /// [`supports_tenant_registry`](crate::core::ResourceStorage::supports_tenant_registry),
    /// which answers the same question for the tenant registry.
    pub fn supports_user_settings(&self) -> bool {
        self.shared_location().is_some()
    }

    /// Resolves the bucket and keyspace holding the per-user settings objects.
    ///
    /// Unlike [`tenant_location`](Self::tenant_location) this takes no
    /// [`TenantContext`]: per-user settings are *user-global*, not per-tenant (a
    /// "default tenant" preference is inherently cross-tenant), and the
    /// [`SettingsStore`](crate::core::SettingsStore) trait accordingly has no
    /// tenant argument.
    ///
    /// When no tenant-independent bucket is configured (bucket-per-tenant with no
    /// `default_system_bucket`) per-user settings cannot be stored. Callers are
    /// expected to have gated on [`supports_user_settings`](Self::supports_user_settings)
    /// first, so reaching this path is a configuration error; it is reported as
    /// one rather than silently writing into some arbitrary tenant's bucket.
    pub(crate) fn settings_location(&self) -> StorageResult<TenantLocation> {
        self.shared_location().ok_or_else(|| {
            StorageError::Backend(BackendError::Internal {
                backend_name: "s3".to_string(),
                message: "per-user settings require a tenant-independent bucket: set \
                          `default_system_bucket` in bucket-per-tenant mode"
                    .to_string(),
                source: None,
            })
        })
    }

    /// Maps a low-level `S3ClientError` to the shared `StorageError` taxonomy.
    ///
    /// This is the error boundary between the S3 SDK layer and the storage
    /// trait layer. Keeping the translation here ensures all storage operations
    /// return consistent error variants regardless of the underlying transport.
    pub(crate) fn map_client_error(&self, error: S3ClientError) -> StorageError {
        Self::map_s3_client_error(error)
    }

    /// [`Self::map_client_error`] for callers that hold an S3 client but no
    /// backend, such as the export output store.
    pub(crate) fn map_s3_client_error(error: S3ClientError) -> StorageError {
        match error {
            S3ClientError::NotFound => StorageError::Backend(BackendError::Unavailable {
                backend_name: "s3".to_string(),
                message: "resource not found in S3".to_string(),
            }),
            // The bucket is missing or invisible: the store is misconfigured. This
            // must always be an error — never an empty read — so a typo'd or
            // deleted bucket can't masquerade as a store with no data in it.
            S3ClientError::BucketNotFound(message) => StorageError::Backend(s3_unavailable(
                "bucket not found or not accessible",
                OBJECT_STORE_BUCKET_TEXT,
                &message,
            )),
            S3ClientError::PreconditionFailed => StorageError::Backend(BackendError::QueryError {
                message: "S3 precondition failed".to_string(),
            }),
            // Transient (#2047): S3 had a conflicting conditional write in flight
            // and wrote nothing. Deliberately NOT `QueryError`, which the
            // resource paths read as a lost precondition (AlreadyExists /
            // VersionConflict). `Unavailable` is served as 503 with Retry-After.
            S3ClientError::ConditionalConflict(message) => StorageError::Backend(s3_unavailable(
                "conflicting concurrent write (HTTP 409)",
                OBJECT_STORE_CONFLICT_TEXT,
                &message,
            )),
            S3ClientError::Throttled(message) => StorageError::Backend(s3_unavailable(
                "throttled",
                OBJECT_STORE_THROTTLED_TEXT,
                &message,
            )),
            S3ClientError::Unavailable(message) => StorageError::Backend(s3_unavailable(
                "unavailable",
                OBJECT_STORE_UNAVAILABLE_TEXT,
                &message,
            )),
            // S3 was reached and refused the server's credentials. Still
            // `Unavailable` (503): the request is not at fault and an expired
            // token recovers on its own. The text says so instead of "could
            // not be reached".
            S3ClientError::AccessDenied(message) => StorageError::Backend(s3_unavailable(
                "access denied",
                OBJECT_STORE_ACCESS_TEXT,
                &message,
            )),
            // `InvalidBucketName` / `InvalidArgument`: S3 refused a request
            // the server built, from a bucket name in its configuration or an
            // argument this provider does not accept, so the client is not at
            // fault. A 500, whose text (S3's sentence, which can quote the
            // bucket or key) the REST layer logs instead of sending.
            S3ClientError::InvalidInput(message) => StorageError::Backend(BackendError::Internal {
                backend_name: "s3".to_string(),
                message: format!("the object store rejected the request as invalid: {message}"),
                source: None,
            }),
            S3ClientError::Internal(message) => StorageError::Backend(BackendError::Internal {
                backend_name: "s3".to_string(),
                message,
                source: None,
            }),
        }
    }
}

#[async_trait]
impl Backend for S3Backend {
    type Connection = S3Connection;

    fn kind(&self) -> BackendKind {
        BackendKind::S3
    }

    fn name(&self) -> &'static str {
        "s3"
    }

    fn supports(&self, capability: BackendCapability) -> bool {
        self.capabilities().contains(&capability)
    }

    fn capabilities(&self) -> Vec<BackendCapability> {
        Self::declared_capabilities_for(&self.config.tenancy_mode)
    }

    async fn acquire(&self) -> Result<Self::Connection, BackendError> {
        Ok(S3Connection)
    }

    async fn release(&self, _conn: Self::Connection) {}

    async fn health_check(&self) -> Result<(), BackendError> {
        self.validate_buckets().await.map_err(|err| match err {
            StorageError::Backend(backend_err) => backend_err,
            other => BackendError::Internal {
                backend_name: "s3".to_string(),
                message: other.to_string(),
                source: None,
            },
        })
    }

    async fn initialize(&self) -> Result<(), BackendError> {
        self.health_check().await
    }

    async fn migrate(&self) -> Result<(), BackendError> {
        // No schema migrations for object storage.
        self.health_check().await
    }
}

/// Applies endpoint-mode defaults without changing standard AWS mode behavior.
fn apply_s3_compatible_endpoint_defaults(config: &mut S3BackendConfig) {
    let has_endpoint_url = config
        .endpoint_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .is_some();

    if !has_endpoint_url {
        return;
    }

    if !config.force_path_style {
        config.force_path_style = true;
    }

    if config.region.is_none() {
        config.region = Some("us-east-1".to_string());
    }
}

/// Drives an async future to completion from synchronous code.
///
/// If a Tokio runtime is already active, the future is driven on a detached
/// thread to avoid nesting runtimes. Otherwise a temporary single-threaded
/// runtime is created for the duration of the call.
fn block_on<F>(future: F) -> StorageResult<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| {
                    StorageError::Backend(BackendError::Internal {
                        backend_name: "s3".to_string(),
                        message: format!("failed to create runtime: {e}"),
                        source: None,
                    })
                })?;
            Ok(rt.block_on(future))
        })
        .join()
        .map_err(|panic_payload| {
            StorageError::Backend(BackendError::Internal {
                backend_name: "s3".to_string(),
                message: format!(
                    "failed to join detached runtime thread: {}",
                    panic_payload_to_message(panic_payload)
                ),
                source: None,
            })
        })?
    } else {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| {
                StorageError::Backend(BackendError::Internal {
                    backend_name: "s3".to_string(),
                    message: format!("failed to create runtime: {e}"),
                    source: None,
                })
            })?;
        Ok(rt.block_on(future))
    }
}

fn panic_payload_to_message(payload: Box<dyn Any + Send + 'static>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_config() -> S3BackendConfig {
        S3BackendConfig {
            tenancy_mode: S3TenancyMode::PrefixPerTenant {
                bucket: "test-bucket".to_string(),
            },
            ..Default::default()
        }
    }

    #[test]
    fn endpoint_defaults_not_applied_in_aws_mode() {
        let mut config = base_config();
        config.endpoint_url = None;
        config.region = None;
        config.force_path_style = false;

        apply_s3_compatible_endpoint_defaults(&mut config);

        assert!(config.region.is_none());
        assert!(!config.force_path_style);
    }

    #[test]
    fn endpoint_defaults_applied_when_endpoint_is_set() {
        let mut config = base_config();
        config.endpoint_url = Some("http://127.0.0.1:9000".to_string());
        config.region = None;
        config.force_path_style = false;

        apply_s3_compatible_endpoint_defaults(&mut config);

        assert_eq!(config.region.as_deref(), Some("us-east-1"));
        assert!(config.force_path_style);
    }

    #[test]
    fn block_on_works_inside_current_thread_runtime() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test runtime");

        rt.block_on(async {
            let value = block_on(async { 7usize }).expect("block_on should work");
            assert_eq!(value, 7);
        });
    }
}

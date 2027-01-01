//! Server configuration for the FHIR REST API.
//!
//! This module provides configuration types for the REST server, supporting
//! both programmatic configuration and environment variable overrides.
//!
//! # Environment Variables
//!
//! | Variable | Default | Description |
//! |----------|---------|-------------|
//! | `HFS_SERVER_PORT` | 8080 | Server port |
//! | `HFS_SERVER_HOST` | 127.0.0.1 | Host to bind |
//! | `HFS_ALLOWED_HOSTS` | (empty) | Host names requests may be addressed to (comma-separated, `*` for any); others get 421. More than one `Host` header gets 400, whatever this is set to. Empty: loopback names and the `HFS_BASE_URL` host on a loopback bind, no check on any other bind |
//! | `HFS_LOG_LEVEL` | info | Log level |
//! | `HFS_MAX_BODY_SIZE` | 134217728 | Max request body (bytes; applies to the decompressed body for compressed requests) |
//! | `HFS_REQUEST_TIMEOUT` | 30 | Request timeout (seconds) |
//! | `HFS_ENABLE_CORS` | true | Enable CORS |
//! | `HFS_CORS_ORIGINS` | * | Allowed origins. With authentication off, a write sent by a page on another origin is refused with `403` unless that origin is listed here (`*` lists none). A `$export` kick-off and `$get-ws-binding-token` sent by `GET` count as writes |
//! | `HFS_CORS_METHODS` | GET,POST,PUT,PATCH,DELETE,OPTIONS | Allowed methods |
//! | `HFS_CORS_HEADERS` | Content-Type,Authorization,Accept,If-Match,If-None-Match,Prefer,Content-Encoding | Allowed headers |
//! | `HFS_DEFAULT_TENANT` | default | Default tenant ID |
//! | `HFS_BASE_URL` | http://localhost:8080 | Server base URL |
//! | `HFS_PUBLIC_URL_FROM_REQUEST` | false | Build links in a response from the address the request came in on (`Host`, or `X-Forwarded-*` from a proxy in `HFS_TRUSTED_PROXIES`), keeping the `HFS_BASE_URL` path; the host must be one `HFS_ALLOWED_HOSTS` admits |
//! | `HFS_NL_SEARCH_ENABLED` | true | Natural-language search master switch: `false` removes the feature entirely (no endpoint, no UI affordance) |
//! | `HFS_NL_SEARCH_API_KEY` | (unset) | LLM provider API key. Present → NL search functional; absent (with ENABLED) → UI shows the setup/teaser state |
//! | `HFS_NL_SEARCH_MODEL` | claude-opus-4-8 | LLM model id for query translation |
//! | `HFS_NL_SEARCH_BASE_URL` | https://api.anthropic.com | LLM endpoint base URL (self-hosted / proxied deployments) |
//! | `HFS_NL_SEARCH_RATE_LIMIT` | 10 | NL search requests allowed per window, per user/tenant (or per IP) |
//! | `HFS_NL_SEARCH_RATE_WINDOW_SECS` | 60 | Rate-limit window size (seconds) |
//! | `HFS_NL_SEARCH_DAILY_LIMIT` | 200 | NL search requests per key per UTC day (slow-drip backstop) |
//! | `HFS_NL_SEARCH_GLOBAL_DAILY_LIMIT` | 10000 | LLM calls NL search may make per UTC day, server-wide, across all keys (`0` disables the ceiling) |
//! | `HFS_NL_SEARCH_MAX_CHARS` | 500 | Maximum accepted input length (characters) |
//! | `HFS_RATE_LIMIT_IPV6_PREFIX` | 64 | Prefix length an unauthenticated IPv6 client is rate limited by (`$nl-search`, bulk-submit status polls); IPv4 clients are limited per address |
//! | `HFS_RATE_LIMIT_IPV6_WIDE_PREFIX` | 48 | Shorter prefix length an unauthenticated IPv6 client is also rate limited by, together with every other client in it, at `HFS_RATE_LIMIT_IPV6_WIDE_FACTOR` times the limit; not applied unless it is shorter than `HFS_RATE_LIMIT_IPV6_PREFIX` |
//! | `HFS_RATE_LIMIT_IPV6_WIDE_FACTOR` | 16 | Multiple of the per-client limits (per window and per day) that all clients in one `HFS_RATE_LIMIT_IPV6_WIDE_PREFIX` network have together (`0` disables the wider limit) |
//! | `HFS_TRUSTED_PROXIES` | (unset) | Comma-separated CIDR blocks or addresses of the reverse proxies in front of the server. Only a connection from one of them has its `X-Forwarded-For` read, and the per-address rate limits (`$nl-search`, bulk-submit status polls) and the bound on failed-authentication log lines and AuditEvents then count the right-most address in it that is not itself a trusted proxy. Unset, the header is never read, so behind a proxy every anonymous client shares the proxy's bucket |
//! | `HFS_DEFAULT_FHIR_VERSION` | R4 (a build without R4 uses its only enabled version, and refuses to start without this setting if it enables more than one) | Default FHIR version (R4, R4B, R5, R6) |
//! | `HFS_TENANT_ROUTING_MODE` | header_only | Tenant routing mode (header_only, url_path, both) |
//! | `HFS_TENANT_STRICT_VALIDATION` | false | Error if URL and header tenant disagree |
//! | `HFS_TENANT_REQUIRE_PROVISIONED` | false | Reject tenants not provisioned via the admin API (registry backends only) |
//! | `HFS_AUTH_TENANT_CLAIM` | tenant_id | JWT claim carrying the tenant id when authentication is enabled (read by `helios-auth`) |
//! | `HFS_TERMINOLOGY_SERVER` | (none) | HTS base URL for `:in` and token `:below`/`:above` search, FHIRPath terminology functions, and the terminology operations HFS forwards |
//! | `HFS_TERMINOLOGY_MAX_RESPONSE_BYTES` | 67108864 | Largest terminology server response body read, in bytes (`0` disables the limit) |
//! | `HFS_VALIDATION_MODE` | off | Write-path validation: off, log, or enforce (422 on invalid) |
//! | `HFS_VALIDATION_META_PROFILES` | true | Validate against `meta.profile` claims |
//! | `HFS_VALIDATION_UNKNOWN_PROFILE` | warn | Unresolvable profiles, and profiles claimed at a version that is not loaded (the loaded version is applied): warn, error, or ignore |
//! | `HFS_VALIDATION_CONSTRAINTS` | true | Evaluate FHIRPath invariants |
//! | `HFS_VALIDATION_CONSTRAINT_BUDGET_MS` | 10000 | Time one resource's FHIRPath invariants may take; it also ends an invariant that is running, and the ones not reached or not finished are reported as one error (0 = no limit) |
//! | `HFS_VALIDATION_SUPPRESS_CONSTRAINTS` | dom-6 | Comma-separated constraint ids to skip |
//! | `HFS_VALIDATION_TERMINOLOGY` | embedded | Required-binding checks: embedded (offline FHIR core value sets), remote (`$validate-code` against `HFS_TERMINOLOGY_SERVER`; an answer over 1 MiB, or over `HFS_TERMINOLOGY_MAX_RESPONSE_BYTES` when that is smaller, fails the check), or off |
//! | `HFS_VALIDATION_TERMINOLOGY_TIMEOUT_MS` | 3000 | Per-check terminology timeout |
//! | `HFS_VALIDATION_TERMINOLOGY_FAIL` | open | Terminology outage posture: open (warn) or closed (error) |
//! | `HFS_VALIDATION_STORED_PROFILES` | true | Maintain per-tenant profile registries from stored StructureDefinitions |
//! | `HFS_REFERENCE_POLICY` | off | Referential integrity on write, a comma-separated list: `enforced` (a literal reference must resolve in the request's tenant, 422 otherwise), `local` (a reference to another server is refused); `off` checks nothing |
//!
//! # Example
//!
//! ```rust
//! use helios_rest::ServerConfig;
//!
//! // Create from environment
//! let config = ServerConfig::from_env();
//!
//! // Or create programmatically
//! let config = ServerConfig {
//!     port: 3000,
//!     host: "0.0.0.0".to_string(),
//!     enable_cors: true,
//!     ..Default::default()
//! };
//! ```

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use clap::{CommandFactory, FromArgMatches, Parser};
use helios_fhir::FhirVersion;
use helios_observability::redact::redact_url;
use helios_persistence::BackendKind;
use helios_persistence::core::database_url::redact_database_url;

use crate::extractors::TrustedProxies;

/// Reads the `HFS_*` settings that are not command-line arguments (the
/// tenancy, bulk-export, bulk-submit and validation settings), from the
/// process environment or, in tests, from given pairs.
///
/// A variable that is set but is not a value of its type keeps its default
/// and is recorded. [`ServerConfig::try_from_env`] then fails with its name and
/// raw value, as it does for a command-line argument, rather than running on
/// a default the operator meant to replace. An empty value is set, as it is
/// for the command-line arguments.
#[derive(Debug, Default)]
struct EnvSettings {
    vars: Option<std::collections::HashMap<String, String>>,
    errors: Vec<String>,
}

impl EnvSettings {
    /// Settings read from `pairs` instead of the process environment.
    #[cfg(test)]
    fn from_pairs<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        Self {
            vars: Some(
                pairs
                    .into_iter()
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect(),
            ),
            errors: Vec::new(),
        }
    }

    /// The value of `key`; `None` when it is unset. A value that is not
    /// Unicode is recorded without its bytes, since the variable may hold a
    /// key.
    fn string(&mut self, key: &str) -> Option<String> {
        if let Some(vars) = &self.vars {
            return vars.get(key).cloned();
        }
        match std::env::var_os(key)?.into_string() {
            Ok(value) => Some(value),
            Err(_) => {
                self.errors.push(format!("{key} is not valid Unicode"));
                None
            }
        }
    }

    /// `key` read by `parse`, or `default` when it is unset or `parse` refuses
    /// it, recorded as not being `expected`.
    fn parsed<T>(
        &mut self,
        key: &str,
        default: T,
        expected: &str,
        parse: impl FnOnce(&str) -> Option<T>,
    ) -> T {
        let Some(raw) = self.string(key) else {
            return default;
        };
        parse(&raw).unwrap_or_else(|| {
            self.errors.push(format!("{key}={raw:?} is not {expected}"));
            default
        })
    }

    /// `true` or `1`, `false` or `0`, in any case.
    fn flag(&mut self, key: &str, default: bool) -> bool {
        self.parsed(
            key,
            default,
            "a boolean (true, false, 1 or 0)",
            |raw| match raw.to_ascii_lowercase().as_str() {
                "true" | "1" => Some(true),
                "false" | "0" => Some(false),
                _ => None,
            },
        )
    }

    fn u64(&mut self, key: &str, default: u64) -> u64 {
        self.parsed(key, default, "a non-negative integer", |raw| {
            raw.parse().ok()
        })
    }

    fn u32(&mut self, key: &str, default: u32) -> u32 {
        self.parsed(key, default, "an integer from 0 to 4294967295", |raw| {
            raw.parse().ok()
        })
    }

    /// One message per variable that was set but could not be read.
    fn into_errors(self) -> Vec<String> {
        self.errors
    }
}

/// Storage backend mode.
///
/// Determines which backend configuration the server uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StorageBackendMode {
    /// SQLite only (default). Zero configuration required.
    #[default]
    Sqlite,
    /// SQLite for CRUD + Elasticsearch for search.
    /// Requires a running Elasticsearch instance.
    SqliteElasticsearch,
    /// PostgreSQL only. Requires a running PostgreSQL instance.
    Postgres,
    /// PostgreSQL for CRUD + Elasticsearch for search.
    /// Requires running PostgreSQL and Elasticsearch instances.
    PostgresElasticsearch,
    /// MongoDB only. Requires a running MongoDB instance.
    MongoDB,
    /// MongoDB for CRUD + Elasticsearch for search.
    /// Requires running MongoDB and Elasticsearch instances.
    MongoDBElasticsearch,
    /// AWS S3 object storage for CRUD, versioning, history, and bulk operations.
    /// Requires AWS credentials via the standard provider chain. No search support.
    S3,
    /// AWS S3 for CRUD/history + Elasticsearch for search.
    /// Requires AWS credentials and a running Elasticsearch instance.
    S3Elasticsearch,
}

impl StorageBackendMode {
    /// Returns the primary storage backend kind for this mode.
    pub fn primary_backend_kind(self) -> BackendKind {
        match self {
            StorageBackendMode::Sqlite | StorageBackendMode::SqliteElasticsearch => {
                BackendKind::Sqlite
            }
            StorageBackendMode::Postgres | StorageBackendMode::PostgresElasticsearch => {
                BackendKind::Postgres
            }
            StorageBackendMode::MongoDB | StorageBackendMode::MongoDBElasticsearch => {
                BackendKind::MongoDB
            }
            StorageBackendMode::S3 | StorageBackendMode::S3Elasticsearch => BackendKind::S3,
        }
    }

    /// Whether search is served by an Elasticsearch secondary in this mode,
    /// so the primary keeps no search index of its own and bulk ingestion
    /// can index into the secondary batch by batch (see
    /// [`BulkSubmitConfig::defaults_for`]).
    pub fn offloads_search(self) -> bool {
        matches!(
            self,
            StorageBackendMode::SqliteElasticsearch
                | StorageBackendMode::PostgresElasticsearch
                | StorageBackendMode::MongoDBElasticsearch
                | StorageBackendMode::S3Elasticsearch
        )
    }
}

impl fmt::Display for StorageBackendMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StorageBackendMode::Sqlite => write!(f, "sqlite"),
            StorageBackendMode::SqliteElasticsearch => write!(f, "sqlite-elasticsearch"),
            StorageBackendMode::Postgres => write!(f, "postgres"),
            StorageBackendMode::PostgresElasticsearch => {
                write!(f, "postgres-elasticsearch")
            }
            StorageBackendMode::MongoDB => write!(f, "mongodb"),
            StorageBackendMode::MongoDBElasticsearch => write!(f, "mongodb-elasticsearch"),
            StorageBackendMode::S3 => write!(f, "s3"),
            StorageBackendMode::S3Elasticsearch => write!(f, "s3-elasticsearch"),
        }
    }
}

impl FromStr for StorageBackendMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().replace('_', "-").as_str() {
            "sqlite" => Ok(StorageBackendMode::Sqlite),
            "sqlite-elasticsearch" | "sqlite-es" => Ok(StorageBackendMode::SqliteElasticsearch),
            "postgres" | "pg" | "postgresql" => Ok(StorageBackendMode::Postgres),
            "postgres-elasticsearch" | "postgres-es" | "pg-elasticsearch" | "pg-es" => {
                Ok(StorageBackendMode::PostgresElasticsearch)
            }
            "mongodb" | "mongo" => Ok(StorageBackendMode::MongoDB),
            "mongodb-elasticsearch" | "mongodb-es" | "mongo-elasticsearch" | "mongo-es" => {
                Ok(StorageBackendMode::MongoDBElasticsearch)
            }
            "s3" | "objectstore" => Ok(StorageBackendMode::S3),
            "s3-elasticsearch" | "s3-es" => Ok(StorageBackendMode::S3Elasticsearch),
            _ => Err(format!(
                "Invalid storage backend '{}'. Valid values: sqlite, sqlite-elasticsearch, postgres, postgres-elasticsearch, mongodb, mongodb-elasticsearch, s3, s3-elasticsearch",
                s
            )),
        }
    }
}

/// Tenant routing mode for multi-tenant deployments.
///
/// Determines how the server identifies tenants from incoming requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TenantRoutingMode {
    /// Tenant identified only from X-Tenant-ID header (default, backward compatible).
    #[default]
    HeaderOnly,
    /// Tenant identified from URL path prefix: `/{tenant}/Patient/123`.
    UrlPath,
    /// Both URL and header supported; URL takes precedence over header.
    Both,
}

impl TenantRoutingMode {
    /// Returns true if URL-based tenant routing is enabled.
    pub fn supports_url_path(&self) -> bool {
        matches!(self, TenantRoutingMode::UrlPath | TenantRoutingMode::Both)
    }

    /// Returns true if header-based tenant routing is enabled.
    pub fn supports_header(&self) -> bool {
        matches!(
            self,
            TenantRoutingMode::HeaderOnly | TenantRoutingMode::Both
        )
    }
}

impl fmt::Display for TenantRoutingMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TenantRoutingMode::HeaderOnly => write!(f, "header_only"),
            TenantRoutingMode::UrlPath => write!(f, "url_path"),
            TenantRoutingMode::Both => write!(f, "both"),
        }
    }
}

impl FromStr for TenantRoutingMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "header_only" | "headeronly" | "header" => Ok(TenantRoutingMode::HeaderOnly),
            "url_path" | "urlpath" | "url" | "path" => Ok(TenantRoutingMode::UrlPath),
            "both" | "combined" => Ok(TenantRoutingMode::Both),
            _ => Err(format!(
                "Invalid tenant routing mode '{}'. Valid values: header_only, url_path, both",
                s
            )),
        }
    }
}

/// For which resource types a `PUT` may create (`HFS_UPDATE_CREATE`, #3611).
///
/// FHIR lets a server accept `PUT [type]/[id]` for an id that does not exist
/// and create the resource under it ("update as create"), and lets it refuse
/// with `405 Method Not Allowed` when it "does not allow client defined ids"
/// (<https://hl7.org/fhir/R5/http.html#update>). This is the choice, per
/// resource type. Where a type is not allowed, only the server assigns its
/// ids: `POST` is the one way to create it through the REST API.
///
/// | value | a `PUT` may create |
/// |---|---|
/// | `true` (default) | every resource type |
/// | `false` | no resource type |
/// | `only:Type,Type` | the listed types |
/// | `except:Type,Type` | every type but the listed ones |
///
/// It governs the update interaction wherever it is reached: `PUT [type]/[id]`,
/// a conditional `PUT [type]?[criteria]` whose body carries an id, and the
/// `PUT` entries of a batch or transaction Bundle. It does not govern loads
/// that are not updates and carry their ids by design (`$bulk-submit`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateCreatePolicy {
    /// A `PUT` may create a resource of any type.
    #[default]
    All,
    /// A `PUT` never creates.
    None,
    /// A `PUT` may create a resource of these types only.
    Only(std::collections::BTreeSet<String>),
    /// A `PUT` may create a resource of every type but these.
    Except(std::collections::BTreeSet<String>),
}

impl UpdateCreatePolicy {
    /// Whether a `PUT` may create a resource of `resource_type`.
    pub fn allows(&self, resource_type: &str) -> bool {
        match self {
            UpdateCreatePolicy::All => true,
            UpdateCreatePolicy::None => false,
            UpdateCreatePolicy::Only(types) => types.contains(resource_type),
            UpdateCreatePolicy::Except(types) => !types.contains(resource_type),
        }
    }

    /// Parses the type list of an `only:` or `except:` value.
    ///
    /// A name that is not a resource type of an enabled FHIR version is an
    /// error rather than an entry that never matches: resource type names are
    /// case-sensitive, and `except:patient` silently protecting nothing is the
    /// opposite of what the operator asked for.
    fn parse_types(form: &str, list: &str) -> Result<std::collections::BTreeSet<String>, String> {
        let mut types = std::collections::BTreeSet::new();
        for name in list
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            let known = FhirVersion::enabled_versions().iter().any(|version| {
                crate::fhir_types::is_valid_resource_type_for_version(name, *version)
            });
            if !known {
                return Err(format!(
                    "Invalid update-create policy: '{name}' is not a resource type of an \
                     enabled FHIR version (names are case-sensitive, e.g. 'Patient')"
                ));
            }
            types.insert(name.to_string());
        }
        if types.is_empty() {
            return Err(format!(
                "Invalid update-create policy: '{form}:' needs at least one resource type, \
                 e.g. '{form}:Patient,Practitioner'"
            ));
        }
        Ok(types)
    }
}

impl fmt::Display for UpdateCreatePolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let join = |types: &std::collections::BTreeSet<String>| {
            types
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(",")
        };
        match self {
            UpdateCreatePolicy::All => write!(f, "true"),
            UpdateCreatePolicy::None => write!(f, "false"),
            UpdateCreatePolicy::Only(types) => write!(f, "only:{}", join(types)),
            UpdateCreatePolicy::Except(types) => write!(f, "except:{}", join(types)),
        }
    }
}

impl FromStr for UpdateCreatePolicy {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let value = s.trim();
        match value.to_ascii_lowercase().as_str() {
            "true" | "all" => return Ok(UpdateCreatePolicy::All),
            "false" | "none" => return Ok(UpdateCreatePolicy::None),
            _ => {}
        }
        // The keyword is case-insensitive like `true`/`false`; the type names
        // after it are not.
        let (form, list) = value.split_once(':').ok_or_else(|| {
            format!(
                "Invalid update-create policy '{s}'. Valid values: true, false, \
                 only:<Type,...>, except:<Type,...>"
            )
        })?;
        match form.trim().to_ascii_lowercase().as_str() {
            "only" => Ok(UpdateCreatePolicy::Only(Self::parse_types("only", list)?)),
            "except" => Ok(UpdateCreatePolicy::Except(Self::parse_types(
                "except", list,
            )?)),
            _ => Err(format!(
                "Invalid update-create policy '{s}'. Valid values: true, false, \
                 only:<Type,...>, except:<Type,...>"
            )),
        }
    }
}

/// Configuration for multi-tenant behavior.
#[derive(Debug, Clone)]
pub struct MultitenancyConfig {
    /// How tenants are identified from requests.
    pub routing_mode: TenantRoutingMode,
    /// If true, error when URL path and header specify different tenants.
    pub strict_validation: bool,
    /// If true, only tenants provisioned through the admin API are valid: a
    /// request resolving to a tenant absent from the registry is rejected rather
    /// than implicitly created. The default (`"default"`) tenant is
    /// auto-provisioned at startup, so single-tenant/unauthenticated deployments
    /// keep working. Only enforced on backends that maintain a tenant registry.
    ///
    /// Defaults to `false` for backward compatibility (ad-hoc tenant ids keep
    /// working); set `HFS_TENANT_REQUIRE_PROVISIONED=true` for the strict model.
    pub require_provisioned_tenant: bool,
}

impl Default for MultitenancyConfig {
    fn default() -> Self {
        Self {
            routing_mode: TenantRoutingMode::HeaderOnly,
            strict_validation: false,
            require_provisioned_tenant: false,
        }
    }
}

/// The startup error for a set `HFS_JWT_TENANT_CLAIM`.
///
/// The variable was read into a field nothing consumed; the claim the bearer
/// provider reads is `HFS_AUTH_TENANT_CLAIM`. A deployment that named its
/// claim through the dead variable kept reading `tenant_id`, so every token
/// without that exact claim was served from the default tenant, silently.
/// Refusing to start is the only answer that cannot be missed.
pub(crate) fn dead_tenant_claim_variable(value: Option<std::ffi::OsString>) -> Option<String> {
    value.map(|_| {
        "HFS_JWT_TENANT_CLAIM is set but is not read by any component; the JWT tenant claim is \
         configured with HFS_AUTH_TENANT_CLAIM (default tenant_id). Set that and unset \
         HFS_JWT_TENANT_CLAIM."
            .to_string()
    })
}

impl MultitenancyConfig {
    /// Creates a new MultitenancyConfig from environment variables. A value
    /// that cannot be read keeps its default; [`ServerConfig::try_from_env`]
    /// reports it.
    pub fn from_env() -> Self {
        Self::read_env(&mut EnvSettings::default())
    }

    fn read_env(env: &mut EnvSettings) -> Self {
        let d = Self::default();
        Self {
            routing_mode: env.parsed(
                "HFS_TENANT_ROUTING_MODE",
                d.routing_mode,
                "a tenant routing mode (header_only, url_path or both)",
                |raw| raw.parse().ok(),
            ),
            strict_validation: env.flag("HFS_TENANT_STRICT_VALIDATION", d.strict_validation),
            require_provisioned_tenant: env.flag(
                "HFS_TENANT_REQUIRE_PROVISIONED",
                d.require_provisioned_tenant,
            ),
        }
    }
}

/// Configuration for the bulk data export subsystem.
#[derive(Debug, Clone)]
pub struct BulkExportConfig {
    /// Master switch — when `false`, the `$export` endpoints return `501`.
    pub enabled: bool,
    /// Output store: `local-fs` or `s3`.
    pub output_backend: String,
    /// Local-FS output root directory.
    pub output_dir: Option<String>,
    /// S3 bucket for output (required when `output_backend = s3`).
    pub s3_bucket: Option<String>,
    /// Manifest access-token posture: `auto`, `true`, or `false`.
    pub requires_access_token: String,
    /// Pre-signed download-URL lifetime, in seconds.
    pub file_url_ttl_secs: u64,
    /// How long output files are retained after job completion, in seconds.
    pub output_ttl_secs: u64,
    /// Maximum jobs this pod runs concurrently.
    pub worker_concurrency: u32,
    /// When `true`, this pod does not run in-process workers.
    pub disable_local_worker: bool,
    /// Cap on simultaneous in-flight jobs per tenant.
    pub max_concurrent_per_tenant: u32,
    /// Server-wide cap on simultaneous in-flight jobs, counted across all
    /// tenants, applied to a kick-off that carries no authenticated
    /// principal. Without authentication the tenant is whatever the caller
    /// names, so the per-tenant cap alone does not bound such a caller.
    pub max_concurrent_anonymous: u32,
    /// Cap on how many times one job may be claimed by a worker.
    ///
    /// A job whose lease expires mid-run is reclaimable; once its claims would
    /// exceed this cap the claim path retires it with an error instead of
    /// handing it to yet another worker (#1041).
    pub max_attempts: u32,
    /// Resources per `fetch_export_batch` call.
    pub batch_size: u32,
    /// Initial lease length issued at claim, in seconds.
    pub lease_duration_secs: u64,
    /// Worker heartbeat cadence, in seconds.
    pub heartbeat_interval_secs: u64,
    /// How often the cleanup task scans for expired outputs, in seconds.
    pub cleanup_interval_secs: u64,
    /// Group export `_since` toggle (`include` / `exclude`).
    ///
    /// When `exclude`, patients whose `Group.member.period.start` is *after*
    /// the request's `_since` are filtered out of the export — implementing
    /// the IG's optional "do not return resources from before the patient
    /// joined the cohort" behavior.
    pub since_newly_added: String,
}

impl Default for BulkExportConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            output_backend: "local-fs".to_string(),
            output_dir: None,
            s3_bucket: None,
            requires_access_token: "auto".to_string(),
            file_url_ttl_secs: 3600,
            output_ttl_secs: 86400,
            worker_concurrency: 2,
            disable_local_worker: false,
            max_concurrent_per_tenant: 4,
            max_concurrent_anonymous: 16,
            max_attempts: 3,
            batch_size: 1000,
            lease_duration_secs: 60,
            heartbeat_interval_secs: 20,
            cleanup_interval_secs: 300,
            since_newly_added: "include".to_string(),
        }
    }
}

impl BulkExportConfig {
    /// Loads bulk-export configuration from `HFS_BULK_EXPORT_*` env vars. A
    /// value that cannot be read keeps its default;
    /// [`ServerConfig::try_from_env`] reports it.
    pub fn from_env() -> Self {
        Self::read_env(&mut EnvSettings::default())
    }

    fn read_env(env: &mut EnvSettings) -> Self {
        let d = Self::default();
        Self {
            enabled: env.flag("HFS_BULK_EXPORT_ENABLED", d.enabled),
            output_backend: env
                .string("HFS_BULK_EXPORT_OUTPUT_BACKEND")
                .unwrap_or(d.output_backend),
            output_dir: env.string("HFS_BULK_EXPORT_OUTPUT_DIR"),
            s3_bucket: env.string("HFS_BULK_EXPORT_S3_BUCKET"),
            requires_access_token: env
                .string("HFS_BULK_EXPORT_REQUIRES_ACCESS_TOKEN")
                .unwrap_or(d.requires_access_token),
            file_url_ttl_secs: env.u64("HFS_BULK_EXPORT_FILE_URL_TTL", d.file_url_ttl_secs),
            output_ttl_secs: env.u64("HFS_BULK_EXPORT_OUTPUT_TTL", d.output_ttl_secs),
            worker_concurrency: env.u32("HFS_BULK_EXPORT_WORKER_CONCURRENCY", d.worker_concurrency),
            disable_local_worker: env.flag(
                "HFS_BULK_EXPORT_DISABLE_LOCAL_WORKER",
                d.disable_local_worker,
            ),
            max_concurrent_per_tenant: env.u32(
                "HFS_BULK_EXPORT_MAX_CONCURRENT_PER_TENANT",
                d.max_concurrent_per_tenant,
            ),
            max_concurrent_anonymous: env.u32(
                "HFS_BULK_EXPORT_MAX_CONCURRENT_ANONYMOUS",
                d.max_concurrent_anonymous,
            ),
            max_attempts: env.u32("HFS_BULK_EXPORT_MAX_ATTEMPTS", d.max_attempts),
            batch_size: env.u32("HFS_BULK_EXPORT_BATCH_SIZE", d.batch_size),
            lease_duration_secs: env.u64("HFS_BULK_EXPORT_LEASE_DURATION", d.lease_duration_secs),
            heartbeat_interval_secs: env.u64(
                "HFS_BULK_EXPORT_HEARTBEAT_INTERVAL",
                d.heartbeat_interval_secs,
            ),
            cleanup_interval_secs: env
                .u64("HFS_BULK_EXPORT_CLEANUP_INTERVAL", d.cleanup_interval_secs),
            since_newly_added: env
                .string("HFS_BULK_EXPORT_SINCE_NEWLY_ADDED")
                .unwrap_or(d.since_newly_added),
        }
    }

    /// Validates the bulk-export configuration.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        if !matches!(self.output_backend.as_str(), "local-fs" | "s3") {
            errors.push(format!(
                "HFS_BULK_EXPORT_OUTPUT_BACKEND '{}' invalid (expected local-fs|s3)",
                self.output_backend
            ));
        }
        if self.output_backend == "s3" && self.s3_bucket.is_none() {
            errors.push("HFS_BULK_EXPORT_S3_BUCKET is required when OUTPUT_BACKEND=s3".to_string());
        }
        if !matches!(
            self.requires_access_token.as_str(),
            "auto" | "true" | "false"
        ) {
            errors.push(format!(
                "HFS_BULK_EXPORT_REQUIRES_ACCESS_TOKEN '{}' invalid (expected auto|true|false)",
                self.requires_access_token
            ));
        }
        // local-fs has no pre-signed-URL capability.
        if self.output_backend == "local-fs" && self.requires_access_token == "false" {
            errors.push(
                "HFS_BULK_EXPORT_REQUIRES_ACCESS_TOKEN=false is invalid with OUTPUT_BACKEND=local-fs"
                    .to_string(),
            );
        }
        if self.file_url_ttl_secs == 0 {
            errors.push("HFS_BULK_EXPORT_FILE_URL_TTL must be > 0".to_string());
        }
        if self.output_ttl_secs == 0 {
            errors.push("HFS_BULK_EXPORT_OUTPUT_TTL must be > 0".to_string());
        }
        if self.worker_concurrency == 0 {
            errors.push("HFS_BULK_EXPORT_WORKER_CONCURRENCY must be >= 1".to_string());
        }
        if self.max_concurrent_per_tenant == 0 {
            errors.push("HFS_BULK_EXPORT_MAX_CONCURRENT_PER_TENANT must be >= 1".to_string());
        }
        if self.max_concurrent_anonymous == 0 {
            errors.push("HFS_BULK_EXPORT_MAX_CONCURRENT_ANONYMOUS must be >= 1".to_string());
        }
        if self.max_attempts == 0 {
            errors.push("HFS_BULK_EXPORT_MAX_ATTEMPTS must be >= 1".to_string());
        }
        if self.batch_size == 0 {
            errors.push("HFS_BULK_EXPORT_BATCH_SIZE must be >= 1".to_string());
        }
        if self.heartbeat_interval_secs == 0 {
            errors.push("HFS_BULK_EXPORT_HEARTBEAT_INTERVAL must be > 0".to_string());
        }
        if self.lease_duration_secs <= self.heartbeat_interval_secs {
            errors.push(
                "HFS_BULK_EXPORT_LEASE_DURATION must be greater than HEARTBEAT_INTERVAL"
                    .to_string(),
            );
        }
        if !matches!(self.since_newly_added.as_str(), "include" | "exclude") {
            errors.push(format!(
                "HFS_BULK_EXPORT_SINCE_NEWLY_ADDED '{}' invalid (expected include|exclude)",
                self.since_newly_added
            ));
        }
        if self.cleanup_interval_secs == 0 {
            errors.push("HFS_BULK_EXPORT_CLEANUP_INTERVAL must be > 0".to_string());
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

/// What a write's literal references are held to, loaded from
/// `HFS_REFERENCE_POLICY` (#3609).
///
/// The two switches are the `CapabilityStatement.rest.resource.referencePolicy`
/// codes of the same names, and `/metadata` advertises the ones that are on.
/// Both are off by default: a reference is then stored as it was sent.
/// `crate::reference_integrity` holds the check.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReferencePolicyConfig {
    /// `enforced`: a literal reference to a resource of this server must
    /// resolve in the request's own tenant, or the write is refused.
    pub enforced: bool,
    /// `local`: a literal reference to another server is refused.
    pub local: bool,
}

impl ReferencePolicyConfig {
    /// The policy `HFS_REFERENCE_POLICY` names: a comma-separated list of
    /// `enforced` and `local`, or `off` (or nothing) for neither. `None` when
    /// an item is none of those.
    pub fn parse(value: &str) -> Option<Self> {
        let mut policy = Self::default();
        let mut off = false;
        let mut items = 0;
        for item in value.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            items += 1;
            match item.to_ascii_lowercase().as_str() {
                "enforced" => policy.enforced = true,
                "local" => policy.local = true,
                "off" => off = true,
                _ => return None,
            }
        }
        // `off` beside another item says two things at once.
        (!off || items == 1).then_some(policy)
    }

    /// Loads the policy from `HFS_REFERENCE_POLICY`. A value that cannot be
    /// read keeps the default; [`ServerConfig::try_from_env`] reports it.
    pub fn from_env() -> Self {
        Self::read_env(&mut EnvSettings::default())
    }

    fn read_env(env: &mut EnvSettings) -> Self {
        env.parsed(
            "HFS_REFERENCE_POLICY",
            Self::default(),
            "off, or a comma-separated list of enforced and local",
            Self::parse,
        )
    }

    /// True when no reference is checked.
    pub fn is_off(&self) -> bool {
        !self.enforced && !self.local
    }

    /// The `referencePolicy` codes to advertise.
    pub fn codes(&self) -> Vec<&'static str> {
        let mut codes = Vec::new();
        if self.enforced {
            codes.push("enforced");
        }
        if self.local {
            codes.push("local");
        }
        codes
    }
}

/// Resource validation configuration, loaded from `HFS_VALIDATION_*`
/// environment variables.
///
/// The `$validate` operation is always available; these settings gate the
/// **write-path** behavior (create/update/batch) and tune the shared
/// validation service.
#[derive(Debug, Clone)]
pub struct ValidationConfig {
    /// Write-path behavior: `off` (skip), `log` (validate, log issues,
    /// proceed), or `enforce` (reject invalid resources with `422`).
    pub mode: String,
    /// Validate against the profiles a resource claims in `meta.profile`.
    pub meta_profiles: bool,
    /// Unresolvable profile references, and references pinned to a version
    /// that is not loaded: `warn`, `error`, or `ignore`.
    pub unknown_profile: String,
    /// Evaluate FHIRPath invariant constraints.
    pub constraints: bool,
    /// How long one resource's FHIRPath invariants may take, in
    /// milliseconds; `0` is no limit. The budget also ends an invariant
    /// that is running when it runs out. Invariants not reached or not
    /// finished in that time are reported as a single error issue, so under
    /// `enforce` a resource that runs out the budget is rejected, not
    /// stored unchecked.
    pub constraint_budget_ms: u64,
    /// Constraint ids never evaluated (comma-separated in the env var).
    pub suppress_constraints: Vec<String>,
    /// Terminology binding checking: `embedded` (default — offline checks
    /// against the FHIR core value sets embedded in helios-fhir-validator),
    /// `remote` (`HFS_TERMINOLOGY_SERVER`'s `ValueSet/$validate-code`), or `off`.
    pub terminology: String,
    /// Per-check terminology timeout, in milliseconds.
    pub terminology_timeout_ms: u64,
    /// Terminology outages: `open` (warn and proceed) or `closed`
    /// (treat as validation errors).
    pub terminology_fail: String,
    /// Maintain per-tenant profile registries from stored
    /// StructureDefinitions (updated on StructureDefinition writes).
    pub stored_profiles: bool,
}

impl Default for ValidationConfig {
    fn default() -> Self {
        Self {
            mode: "off".to_string(),
            meta_profiles: true,
            unknown_profile: "warn".to_string(),
            constraints: true,
            constraint_budget_ms: 10_000,
            suppress_constraints: vec!["dom-6".to_string()],
            terminology: "embedded".to_string(),
            terminology_timeout_ms: 3000,
            terminology_fail: "open".to_string(),
            stored_profiles: true,
        }
    }
}

impl ValidationConfig {
    /// Loads validation configuration from `HFS_VALIDATION_*` env vars. A
    /// value that cannot be read keeps its default;
    /// [`ServerConfig::try_from_env`] reports it.
    pub fn from_env() -> Self {
        Self::read_env(&mut EnvSettings::default())
    }

    fn read_env(env: &mut EnvSettings) -> Self {
        let d = Self::default();
        Self {
            mode: env.string("HFS_VALIDATION_MODE").unwrap_or(d.mode),
            meta_profiles: env.flag("HFS_VALIDATION_META_PROFILES", d.meta_profiles),
            unknown_profile: env
                .string("HFS_VALIDATION_UNKNOWN_PROFILE")
                .unwrap_or(d.unknown_profile),
            constraints: env.flag("HFS_VALIDATION_CONSTRAINTS", d.constraints),
            constraint_budget_ms: env.u64(
                "HFS_VALIDATION_CONSTRAINT_BUDGET_MS",
                d.constraint_budget_ms,
            ),
            suppress_constraints: env
                .string("HFS_VALIDATION_SUPPRESS_CONSTRAINTS")
                .map(|s| {
                    s.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or(d.suppress_constraints),
            terminology: env
                .string("HFS_VALIDATION_TERMINOLOGY")
                .unwrap_or(d.terminology),
            terminology_timeout_ms: env.u64(
                "HFS_VALIDATION_TERMINOLOGY_TIMEOUT_MS",
                d.terminology_timeout_ms,
            ),
            terminology_fail: env
                .string("HFS_VALIDATION_TERMINOLOGY_FAIL")
                .unwrap_or(d.terminology_fail),
            stored_profiles: env.flag("HFS_VALIDATION_STORED_PROFILES", d.stored_profiles),
        }
    }

    /// Validates the validation configuration.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        if !matches!(self.mode.as_str(), "off" | "log" | "enforce") {
            errors.push(format!(
                "HFS_VALIDATION_MODE '{}' invalid (expected off|log|enforce)",
                self.mode
            ));
        }
        if !matches!(self.unknown_profile.as_str(), "warn" | "error" | "ignore") {
            errors.push(format!(
                "HFS_VALIDATION_UNKNOWN_PROFILE '{}' invalid (expected warn|error|ignore)",
                self.unknown_profile
            ));
        }
        if !matches!(self.terminology.as_str(), "off" | "embedded" | "remote") {
            errors.push(format!(
                "HFS_VALIDATION_TERMINOLOGY '{}' invalid (expected off|embedded|remote)",
                self.terminology
            ));
        }
        if !matches!(self.terminology_fail.as_str(), "open" | "closed") {
            errors.push(format!(
                "HFS_VALIDATION_TERMINOLOGY_FAIL '{}' invalid (expected open|closed)",
                self.terminology_fail
            ));
        }
        if self.terminology_timeout_ms == 0 {
            errors.push("HFS_VALIDATION_TERMINOLOGY_TIMEOUT_MS must be > 0".to_string());
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

/// Bulk Data **Submit** (`$bulk-submit`) configuration, loaded from
/// `HFS_BULK_SUBMIT_*` environment variables.
///
/// HFS acts as the Data Consumer: it accepts submissions, fetches the referenced
/// manifests/files, ingests them, and serves a status manifest whose
/// `output`/`outcome`/`deleted` artifacts are written to the output store below.
// `Debug` is hand-written below: it redacts the private and decryption keys.
#[derive(Clone)]
pub struct BulkSubmitConfig {
    /// Master switch — when `false`, the `$bulk-submit` endpoints return `501`.
    pub enabled: bool,
    /// Output store for status artifacts: `local-fs` or `s3`.
    pub output_backend: String,
    /// Local-FS output root directory.
    pub output_dir: Option<String>,
    /// S3 bucket for status artifacts (required when `output_backend = s3`).
    pub s3_bucket: Option<String>,
    /// Manifest access-token posture: `auto`, `true`, or `false`.
    pub requires_access_token: String,
    /// Pre-signed download-URL lifetime, in seconds.
    pub file_url_ttl_secs: u64,
    /// Retention in seconds, counted from a submission's last activity
    /// (`updated_at`). A completed or aborted submission past it is purged
    /// whole: output files, manifests, receipts and change records. An idle
    /// in-progress submission with no pending or processing manifest is
    /// aborted first and purged one TTL later; one with such a manifest is
    /// never purged.
    pub output_ttl_secs: u64,
    /// Maximum manifests this pod ingests concurrently.
    pub worker_concurrency: u32,
    /// How many of a single manifest's `output` files a worker ingests at once
    /// (fan-out). `1` keeps sequential inline scheduling. On standalone
    /// PostgreSQL, an effective value above `1` runs each admitted output file
    /// in an independent Tokio task. This changes scheduling for existing
    /// standalone PostgreSQL deployments configured above `1`; setting `1`
    /// restores inline scheduling and reduces file concurrency to one. There is
    /// no switch that retains inline scheduling above `1`. Every other storage
    /// mode, including PostgreSQL plus Elasticsearch, keeps inline scheduling
    /// at its current effective concurrency. Set with
    /// `HFS_BULK_SUBMIT_FILE_CONCURRENCY`.
    ///
    /// This is the *configured* value. SQLite ignores it and always ingests one
    /// file at a time — see [`Self::effective_file_concurrency`].
    pub file_concurrency: u32,
    /// Bulk fast-load (#903): ingest without search-index/FTS writes and
    /// rebuild them with an automatic per-type reindex when each manifest
    /// finishes. Reads and history are complete throughout; search sees a
    /// manifest's resources once its reindex lands.
    ///
    /// Defaults to `true` when the primary owns search (#946), and to `false`
    /// when search is offloaded to an Elasticsearch secondary
    /// ([`StorageBackendMode::offloads_search`], resolved by
    /// [`Self::defaults_for`] at startup; #1749). On an ES composite the
    /// primary extracts nothing either way, so deferring buys no ingest-side
    /// saving: it only moves the whole Elasticsearch write *after* the
    /// ingest, as a single-stream rebuild that re-reads every resource —
    /// measured on the 72k Synthea mix on pg-es at 9.8 s inline against
    /// 73 s deferred + rebuild, with the rebuild re-reading the corpus from
    /// PostgreSQL. The batch-by-batch sink overlaps the Elasticsearch work
    /// with the ingest instead, and the deferred reindex still repairs
    /// whatever the sink could not index (#1666). When the primary owns
    /// search, `true` keeps trading the durability property below for speed.
    /// Both are measured, and both are reproducible from
    /// `crates/hfs/tests/bulk_submit/run_defer_indexing_benchmark.sh` and
    /// `run_defer_indexing_crash_check.sh`:
    ///
    /// - Speed: end to end — kick-off until search returns every resource —
    ///   `true` measured ~1.2x faster, winning all 15 interleaved rounds on an
    ///   idle machine. Stopping the clock at the `200` instead gives 3.3x, but
    ///   that instant is before search works. The ~6.7x sometimes quoted comes
    ///   from `bulk_submit_bench` without its `--reindex` stage, which then
    ///   measures ingestion with the indexing work removed; with `--reindex`
    ///   it runs the same rebuild the worker's hook does and reports both.
    /// - Durability: the rebuild starts only after the manifest is already
    ///   terminal and is fire-and-forget, so `$bulk-submit-status` reports
    ///   `200` while search is still incomplete; the job exists only in an
    ///   in-memory map, no column records that indexing is outstanding, and
    ///   nothing re-fires it at startup. That window is the gap between the
    ///   two clocks above — a median of 14.0s under `true` against 0.4s under
    ///   `false`, at 10 000 resources, and it widens with volume. A restart
    ///   inside it leaves resources stored and readable by id but absent from
    ///   search until an operator runs `$reindex` by hand — measured at 16k of
    ///   20k resources.
    ///
    /// Set `HFS_BULK_SUBMIT_DEFER_INDEXING=false` to give up the speed and
    /// close that window.
    ///
    /// This is the single switch for *when* indexing happens; HFS picks the
    /// *mechanism* from the deployment (#1242). When the primary owns search,
    /// `false` writes the index in the batch's own transaction. When search is
    /// offloaded to an Elasticsearch secondary, `false` selects the
    /// `IngestIndexSink` that indexes batch by batch (#1127), and the four
    /// `HFS_BULK_SUBMIT_INDEX_*` knobs apply. The former
    /// `HFS_BULK_SUBMIT_INDEX_DURING_INGEST` flag, which named that mechanism
    /// explicitly and produced a dead flag combination, is gone.
    pub defer_indexing: bool,
    /// Bulk index rebuild for the deferred reindex (SQLite and PostgreSQL):
    /// drop the `search_index` value indexes for the duration of each
    /// rebuild and build them once, sorted, when it finishes. SQLite:
    /// measured 27% faster on a 72k-resource rebuild with everything in
    /// memory; the sorted build is sequential I/O, so the gap widens on loads
    /// whose b-trees outgrow the page cache. PostgreSQL: the write side of a
    /// 72k-resource rebuild ~27% faster at reindex width 1, ~5% at width 8,
    /// and 31% less WAL on 300k resources at width 8 (wall clock there
    /// within run-to-run noise); the indexes are
    /// rebuilt `HFS_PG_BULK_INDEX_BUILD_CONCURRENCY` (default 4) at a time
    /// with `maintenance_work_mem` = `HFS_PG_BULK_INDEX_MAINTENANCE_WORK_MEM`
    /// (default `256MB`), the window is shared across HFS processes through a
    /// session advisory lock, and dropped definitions are recorded in
    /// `search_index_deferred_indexes` so a crashed run is healed at the next
    /// startup. The cost: while a rebuild runs, search on that database is
    /// unindexed for **every** tenant and type, and the final index build
    /// holds the write lock for as long as it takes. Meant for the initial
    /// load of a large corpus on a server that is not serving traffic; `false`
    /// by default. Ignored when search is offloaded to a secondary. Set with
    /// `HFS_BULK_SUBMIT_BULK_INDEX_REBUILD`. On PostgreSQL, also setting
    /// `HFS_BULK_SUBMIT_BULK_INDEX_REBUILD_SINCE=true` and
    /// `HFS_PG_BULK_INDEX_REBUILD_FTS=true` extends bulk rebuild to
    /// whole-store time-scoped deferred runs and defers `resource_fts` GIN
    /// indexes; raising PostgreSQL `max_wal_size` (8–16 GB) and
    /// `checkpoint_timeout` (30 min) is recommended during bulk rebuilds to
    /// avoid forced checkpoint stalls.
    pub bulk_index_rebuild: bool,
    /// Safety margin, in seconds, subtracted from a manifest's registration
    /// time to get the `last_updated` floor its deferred rebuild starts at
    /// (#945 L3): the rebuild after a manifest walks only resources of its
    /// types stored since then, instead of the types whole, tenant-wide — a
    /// 5,000-resource increment into a tenant of millions costs the 5,000.
    /// Clock skew between the node that registered the manifest and the
    /// node that ingested it must stay within the margin, or resources
    /// stamped before the floor are left unindexed until a manual `$reindex`
    /// of their type. Default 900 (15 minutes). Set with
    /// `HFS_BULK_SUBMIT_REINDEX_SINCE_MARGIN`.
    pub reindex_since_margin_secs: u64,
    /// Up to this many entries, a finished manifest's receipts name the
    /// resources its deferred rebuild fetches one by one — exact on every
    /// backend, S3 included, which has no time index. Above it, or at `0`,
    /// the rebuild is scoped by time instead (see
    /// [`Self::reindex_since_margin_secs`]). Default 50000. Set with
    /// `HFS_BULK_SUBMIT_REINDEX_IDS_MAX`.
    pub reindex_ids_max: u64,
    /// When `true`, this pod does not run in-process submit workers.
    pub disable_local_worker: bool,
    /// Cap on simultaneous in-flight submissions per tenant.
    pub max_concurrent_per_tenant: u32,
    /// Server-wide cap on simultaneous in-flight submissions, counted across
    /// all tenants, applied to a kick-off that carries no authenticated
    /// principal. Without authentication the tenant is whatever the caller
    /// names, so the per-tenant cap alone does not bound such a caller.
    pub max_concurrent_anonymous: u32,
    /// Cap on the manifests one submission may have queued — `pending` or
    /// `processing` — at a time. A submission holds a single place under the
    /// two caps above however many manifests it carries, so without this one
    /// open submission could queue work without bound.
    pub max_queued_manifests_per_submission: u32,
    /// Resources per ingestion batch — one database transaction per batch.
    /// Defaults to `1000`. The engine ran at `100` for a long time on the
    /// strength of one measurement taken with index-during-ingest on (382 s
    /// at 1000 against 252 s at 100, #1127); with the deferred rebuild that
    /// has been the default since #903, a 1000-entry batch measured 19 %
    /// faster on SQLite (72k Synthea resources: 3.77 s at 100 against 3.05 s
    /// at 1000, and the same ordering with inline indexing: 23.4 s against
    /// 19.7 s), and on PostgreSQL and MongoDB it cuts the per-batch round
    /// trips tenfold. Memory per in-flight batch grows with it (about 5 MB
    /// for a batch of Observations). Set with `HFS_BULK_SUBMIT_BATCH_SIZE`.
    pub batch_size: u32,
    /// How many batches of one output file the ingest writes concurrently.
    /// The per-file stream always parses the next batch while the current
    /// one writes; above `1` it also keeps that many batches in flight on
    /// the concurrent-writer backends (PostgreSQL, MongoDB, S3), with the
    /// file watermark and manifest counters still charged in file order so
    /// receipts, resume-after-crash and rollback keep their semantics. Each
    /// PostgreSQL batch holds a pooled connection for its transaction, so
    /// `file_concurrency × batch_writers` should stay well below
    /// `HFS_PG_MAX_CONNECTIONS` (the engine caps it at half the pool). Forced
    /// to `1` when `max_errors` / `continue_on_error = false` can stop a
    /// file mid-way. Defaults to `4`. Set with `HFS_BULK_SUBMIT_BATCH_WRITERS`.
    ///
    /// This is the *configured* value: the engine caps it, and SQLite always
    /// writes a file's batches one at a time (one write lock, #942).
    pub batch_writers: u32,
    /// Longest line of an NDJSON input file the ingest buffers before parsing
    /// it. A longer line is rejected like a malformed one and its bytes are
    /// discarded up to the next newline. Defaults to the REST API's body
    /// ceiling (128 MiB). Set with `HFS_BULK_SUBMIT_MAX_LINE_BYTES`.
    pub max_line_bytes: u64,
    /// How long the input-file fetcher waits for the next bytes of a
    /// response before treating the body as broken and resuming it with a
    /// `Range` request, in seconds (#1127). Set with
    /// `HFS_BULK_SUBMIT_FETCH_READ_TIMEOUT`.
    pub fetch_read_timeout_secs: u64,
    /// Wall-clock budget, in seconds, for fetching one remote Bulk Export
    /// manifest. The idle read timeout above cannot bound a body that keeps
    /// producing bytes; past this budget the manifest fails with a fetch
    /// error and the worker moves on. Set with
    /// `HFS_BULK_SUBMIT_MANIFEST_FETCH_TIMEOUT`.
    pub manifest_fetch_timeout_secs: u64,
    /// Wall-clock budget, in seconds, for sizing a manifest's output files
    /// before the ingest. Sizing only feeds the progress percentage; past
    /// this budget the worker stops probing, treats the byte total as
    /// unknown, and ingests, learning each file's size as it opens it. Set
    /// with `HFS_BULK_SUBMIT_SIZING_TIMEOUT`.
    pub sizing_timeout_secs: u64,
    /// Claims one manifest may use in a row without making progress. A run
    /// that crashes the worker, hangs, or loses its lease leaves the manifest
    /// to be claimed again; the claim past this cap fails it instead. A
    /// graceful-shutdown release does not count, and a run that finishes an
    /// input file or commits new entries starts the count over.
    /// Set with `HFS_BULK_SUBMIT_MAX_ATTEMPTS`.
    pub max_attempts: u32,
    /// Wall-clock budget, in seconds, for downloading one JWE-encrypted input
    /// file, which is buffered whole before it can be decrypted. As for the
    /// manifest, the idle read timeout cannot bound a body that keeps
    /// producing bytes; past this budget the file fails and is not fetched
    /// again. Set with `HFS_BULK_SUBMIT_ENCRYPTED_FILE_FETCH_TIMEOUT`.
    pub encrypted_file_fetch_timeout_secs: u64,
    /// Wall-clock budget, in seconds, one run of a manifest may spend on
    /// input files that could not be fetched, added up across its files: a
    /// file that could not be opened, and a file whose stream failed after
    /// it opened, charged from the start of its fetch to the failure. An
    /// encrypted file is downloaded whole as part of opening it, so every
    /// file that runs out of the budget above is charged here. Files read to
    /// their end are never charged. Once the sum
    /// reaches this budget the remaining files are not fetched and the
    /// manifest fails. Set with `HFS_BULK_SUBMIT_FAILED_FETCH_BUDGET`.
    pub failed_fetch_budget_secs: u64,
    /// Most files one manifest may list, `output` and `deleted` together. A
    /// manifest listing more fails with one error naming this setting,
    /// before any of its files is fetched. Each file that fails or is
    /// skipped writes its own error artifact and progress update, so this
    /// also bounds those per manifest. Set with
    /// `HFS_BULK_SUBMIT_MAX_MANIFEST_FILES`.
    pub max_manifest_files: u64,
    /// Wall-clock ceiling, in seconds, on one run of a manifest, counted
    /// from the moment a worker starts the run. `None`, the default, sets no
    /// ceiling. The minimum stream rate below bounds how slowly an origin
    /// may send, not for how long, so an origin sending just above it holds
    /// a worker for as long as it likes; this bounds that time. Past it the
    /// file being read is stopped, the remaining files are not fetched and
    /// the manifest fails with an error naming this setting; it is not run
    /// again. What it stored stays stored. Set with
    /// `HFS_BULK_SUBMIT_MAX_MANIFEST_SECS`.
    pub max_manifest_secs: Option<u64>,
    /// Ceiling, in decoded bytes, on a Bulk Export manifest the worker
    /// fetches; the manifest is read whole. Set with
    /// `HFS_BULK_SUBMIT_MAX_MANIFEST_BYTES`.
    pub max_manifest_bytes: u64,
    /// Ceiling, in decoded bytes, on a JWE-encrypted input file; encrypted
    /// files are read whole, since the authentication tag trails the
    /// ciphertext. Unencrypted NDJSON streams and has no ceiling. Set with
    /// `HFS_BULK_SUBMIT_MAX_ENCRYPTED_FILE_BYTES`.
    pub max_encrypted_file_bytes: u64,
    /// Floor, in wire bytes per second, on the average rate of a streamed
    /// (unencrypted) input file. The idle read timeout cannot end a body
    /// that keeps producing a little; a file whose origin averages below
    /// this over a window fails and is not fetched again. `0` sets no
    /// floor. Set with `HFS_BULK_SUBMIT_MIN_STREAM_BYTES_PER_SEC`.
    pub min_stream_bytes_per_sec: u64,
    /// Seconds spent waiting on the origin over which
    /// [`Self::min_stream_bytes_per_sec`] is averaged. Set with
    /// `HFS_BULK_SUBMIT_MIN_STREAM_WINDOW`.
    pub min_stream_window_secs: u64,
    /// Memory, in bytes, that the JWE-encrypted input files being downloaded,
    /// decrypted or read may hold together across every worker of the
    /// process. A file is charged four times its size, waits while the
    /// charge is not free, and releases it when it has been read. `0`, the
    /// default, is four times `max_encrypted_file_bytes`: room for one file
    /// at the ceiling. Set with
    /// `HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_BUDGET_BYTES`.
    pub encrypted_memory_budget_bytes: u64,
    /// Seconds one JWE-encrypted input file may wait for
    /// [`Self::encrypted_memory_budget_bytes`], all its waits together. Past
    /// it the file fails, so its worker is not held for as long as other
    /// files keep the budget. Set with
    /// `HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_WAIT_TIMEOUT`.
    pub encrypted_memory_wait_timeout_secs: u64,
    /// Leave an existing resource untouched when a submitted resource is
    /// identical to it (ignoring `meta.versionId`/`meta.lastUpdated`), so
    /// replaying a manifest writes no new versions (#1127). Off by default.
    /// Set with `HFS_BULK_SUBMIT_SKIP_UNCHANGED`.
    pub skip_unchanged: bool,
    /// Batches each index-during-ingest writer may hold queued before the
    /// ingest waits for it. Set with `HFS_BULK_SUBMIT_INDEX_QUEUE`.
    pub index_queue: u32,
    /// Index-during-ingest writer tasks; a resource always goes to the same
    /// writer so its versions are indexed in order. Set with
    /// `HFS_BULK_SUBMIT_INDEX_CONCURRENCY`.
    pub index_concurrency: u32,
    /// Queued batches an index-during-ingest writer merges into one write to
    /// the secondary. Measured: raising it from 4 to 16 made ingest 34 %
    /// slower. Set with `HFS_BULK_SUBMIT_INDEX_COALESCE`.
    pub index_coalesce: u32,
    /// Longest the ingest waits for room in an index-during-ingest queue while
    /// the secondary accepts no write, and longest one write may take, in
    /// seconds; past it the batch is marked unindexed and repaired by the
    /// deferred reindex instead of stalling the writer and the lease. Set with
    /// `HFS_BULK_SUBMIT_INDEX_MAX_WAIT`.
    pub index_max_wait_secs: u64,
    /// Most bytes of resource content one index-during-ingest write to the
    /// secondary carries; a larger coalesced page goes out in several writes,
    /// each within its own `HFS_BULK_SUBMIT_INDEX_MAX_WAIT`. `0` = unbounded.
    /// Set with `HFS_BULK_SUBMIT_INDEX_PAGE_BYTES` (#939).
    pub index_page_bytes: u64,
    /// Most bytes of resource content each index-during-ingest writer holds,
    /// queued and being written, before the ingest waits for it. `0` =
    /// unbounded. Set with `HFS_BULK_SUBMIT_INDEX_QUEUE_BYTES` (#1640).
    pub index_queue_bytes: u64,
    /// Most bytes of resource content all index-during-ingest writers
    /// together have in writes to the secondary at once; caps
    /// [`Self::index_page_bytes`]. `0` = unbounded. Set with
    /// `HFS_BULK_SUBMIT_INDEX_IN_FLIGHT_BYTES` (#1640).
    pub index_in_flight_bytes: u64,
    /// Initial lease length issued at manifest claim, in seconds.
    pub lease_duration_secs: u64,
    /// Worker heartbeat cadence, in seconds.
    pub heartbeat_interval_secs: u64,
    /// How often the cleanup task scans for expired submissions, in seconds.
    pub cleanup_interval_secs: u64,
    /// When `true`, reject a new submission while one is in-progress (`429`).
    pub block_concurrent_submission: bool,
    /// OAuth `client_id` HFS presents when fetching protected provider files.
    pub client_id: Option<String>,
    /// PEM private key HFS signs its `private_key_jwt` client assertion with.
    pub private_key: Option<String>,
    /// Signing algorithm for the client assertion (`ES384` or `RS384`).
    pub signing_alg: String,
    /// P-256/P-384 private key(s) HFS decrypts asymmetrically addressed JWEs
    /// with — PEM (PKCS#8/SEC1) or a JWK / JWK Set. Only needed when a Data
    /// Provider delivers the `fileEncryptionKey` content-encryption key wrapped
    /// to an HFS public key (`ECDH-ES*`); `dir` and the `A*KW` families use the
    /// symmetric key in `fileEncryptionKey.value` and need no configuration.
    /// RSA keys are rejected — see [`crate::jwe`] for why.
    pub decryption_key: Option<String>,
    /// Key material the server seals each manifest's stored `fileRequestHeader`
    /// values and `fileEncryptionKey` under before they reach the job store
    /// (GHSA-g93p-8hm6-4f25): any random secret of at least 32 characters,
    /// the same on every instance. Unset, they are sealed under a key the
    /// process keeps in memory only, so a manifest that carries either and is
    /// unfinished at a restart, or claimed by another instance, fails. See
    /// [`helios_persistence::core::bulk_submit_secrets`].
    pub secrets_key: Option<String>,
    /// Read scope requested for the outbound file-retrieval token.
    pub outbound_scope: String,
    /// Origins (`scheme://host[:port]`) trusted as Data Providers: the only
    /// origins `$bulk-submit` fetches from (`manifestUrl`, `oauthMetadataUrl`,
    /// manifest output URLs, redirects) and where the client assertion may be
    /// presented. An entry is a bare origin or
    /// `provider=>destination1|destination2`, the origin of a token endpoint
    /// and the origins its tokens may be sent to; a token goes nowhere else
    /// but its own token endpoint's origin. Empty permits
    /// every origin, confines each token to its token endpoint's origin, and
    /// keeps the status or transport detail of a failed fetch out of the
    /// submitter's error artifact.
    pub trusted_providers: Vec<String>,
    /// With no trusted provider listed, lets `$bulk-submit` reach loopback,
    /// private (RFC 1918 / RFC 4193), link-local and shared addresses, cloud
    /// instance metadata included. Off by default; for local development, CI
    /// fixtures, and providers inside the operator's own network. Set with
    /// `HFS_BULK_SUBMIT_ALLOW_PRIVATE_NETWORKS`.
    pub allow_private_networks: bool,
    /// The Data Providers each tenant may have HFS fetch from with its
    /// outbound client identity, as `location=tenant1|tenant2` entries
    /// (`HFS_BULK_SUBMIT_PROVIDER_TENANTS`, comma-separated). A location is
    /// an origin, optionally followed by a path prefix. With outbound OAuth
    /// configured (`client_id` and `private_key`), a kick-off that names an
    /// `oauthMetadataUrl` is refused unless that URL and the `manifestUrl`
    /// are at locations mapped to its tenant, and the worker obtains or
    /// attaches a token only for URLs at such locations; empty maps no
    /// provider. See [`crate::bulk_submit_oauth::ProviderTenants`].
    pub provider_tenants: Vec<String>,
    /// The Data Provider locations at which HFS uses its outbound client
    /// identity only on behalf of listed clients (token `sub`), as
    /// `location=client1|client2` entries (`HFS_BULK_SUBMIT_PROVIDER_CLIENTS`,
    /// comma-separated, #3249). A location is written as in
    /// `provider_tenants`. With outbound OAuth configured, a kick-off that
    /// names an `oauthMetadataUrl` is refused with `403` when that URL or the
    /// `manifestUrl` is at a listed location that does not list its client,
    /// and the worker obtains or attaches a token for a URL at such a
    /// location only when it lists the submission's owner; empty restricts no
    /// location. See [`crate::bulk_submit_oauth::ProviderClients`].
    pub provider_clients: Vec<String>,
    /// The submitter Identifiers each authenticated client (token `sub`) may
    /// use, as `client=system|value` entries (`HFS_BULK_SUBMIT_SUBMITTERS`,
    /// comma-separated). Set, a kick-off or status kick-off naming a
    /// submitter its client is not mapped to is refused with `403`; empty
    /// binds no submitter to a client (#2701). See
    /// [`crate::bulk_submit_submitters::SubmitterClients`].
    pub submitters: Vec<String>,
    /// Lets the outbound client identity (`client_id` and `private_key`) be
    /// used while authentication is disabled, where the tenant of a request
    /// is whatever the caller sends and `provider_tenants` confines nothing.
    /// Off by default, and the server then refuses to start in that
    /// configuration; for local development and CI. Set with
    /// `HFS_BULK_SUBMIT_ALLOW_OUTBOUND_OAUTH_WITHOUT_AUTH`.
    pub allow_outbound_oauth_without_auth: bool,
    /// `Retry-After` (seconds) advertised on an in-progress status poll once
    /// ingestion is under way.
    pub retry_after_secs: u64,
    /// `Retry-After` (seconds) advertised while a submission is still
    /// *pre-ingest*: queued for a worker, reading the remote manifest, or
    /// sizing/downloading its files (#953). Those phases turn over in seconds,
    /// so a poller honouring the ingest-phase cadence would sleep through all
    /// of them and only ever see the first one. Clamped at read time by
    /// [`Self::effective_pre_ingest_retry_after_secs`].
    pub pre_ingest_retry_after_secs: u64,
    /// Maximum `output` + `outcome` + `deleted` entries per status-manifest page.
    ///
    /// Larger result sets are split across pages chained by the manifest's
    /// `link[]` `next` relation. `0` disables pagination (single manifest).
    pub manifest_page_size: u32,
    /// Status polls allowed per client, per submission, per rate window, and
    /// poll, cancel and file requests answering `404` for their token allowed
    /// per client per rate window. `0` disables poll rate limiting.
    pub poll_rate_limit: u32,
    /// Sliding window for [`Self::poll_rate_limit`], in seconds.
    pub poll_rate_window_secs: u64,
    /// Per-entry receipt persistence mode (`HFS_BULK_SUBMIT_RECEIPT_MODE`):
    /// `"all"` (default) or `"errors_only"`.
    pub receipt_mode: String,
    /// Whether PostgreSQL bulk submit records per-entry rollback entries in
    /// `bulk_submission_changes` (`HFS_BULK_SUBMIT_RECORD_CHANGES`). Defaults
    /// to `true`.
    pub record_changes: bool,
    /// Whether PostgreSQL resource purges skip already-blank change rows.
    pub skip_null_purge_updates: bool,
    /// Whether PostgreSQL expires submissions in separately committed chunks.
    pub chunked_purge: bool,
}

/// Prints the keys as `[redacted]` (#2149). Destructures every field, so a
/// new field fails to compile until it is listed here.
impl fmt::Debug for BulkSubmitConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            enabled,
            output_backend,
            output_dir,
            s3_bucket,
            requires_access_token,
            file_url_ttl_secs,
            output_ttl_secs,
            worker_concurrency,
            file_concurrency,
            defer_indexing,
            bulk_index_rebuild,
            reindex_since_margin_secs,
            reindex_ids_max,
            disable_local_worker,
            max_concurrent_per_tenant,
            max_concurrent_anonymous,
            max_queued_manifests_per_submission,
            batch_size,
            batch_writers,
            max_line_bytes,
            fetch_read_timeout_secs,
            manifest_fetch_timeout_secs,
            sizing_timeout_secs,
            max_attempts,
            encrypted_file_fetch_timeout_secs,
            failed_fetch_budget_secs,
            max_manifest_files,
            max_manifest_secs,
            max_manifest_bytes,
            max_encrypted_file_bytes,
            min_stream_bytes_per_sec,
            min_stream_window_secs,
            encrypted_memory_budget_bytes,
            encrypted_memory_wait_timeout_secs,
            skip_unchanged,
            index_queue,
            index_concurrency,
            index_coalesce,
            index_max_wait_secs,
            index_page_bytes,
            index_queue_bytes,
            index_in_flight_bytes,
            lease_duration_secs,
            heartbeat_interval_secs,
            cleanup_interval_secs,
            block_concurrent_submission,
            client_id,
            private_key,
            signing_alg,
            decryption_key,
            secrets_key,
            outbound_scope,
            trusted_providers,
            allow_private_networks,
            provider_tenants,
            provider_clients,
            submitters,
            allow_outbound_oauth_without_auth,
            retry_after_secs,
            pre_ingest_retry_after_secs,
            manifest_page_size,
            poll_rate_limit,
            poll_rate_window_secs,
            receipt_mode,
            record_changes,
            skip_null_purge_updates,
            chunked_purge,
        } = self;
        f.debug_struct("BulkSubmitConfig")
            .field("enabled", enabled)
            .field("output_backend", output_backend)
            .field("output_dir", output_dir)
            .field("s3_bucket", s3_bucket)
            .field("requires_access_token", requires_access_token)
            .field("file_url_ttl_secs", file_url_ttl_secs)
            .field("output_ttl_secs", output_ttl_secs)
            .field("worker_concurrency", worker_concurrency)
            .field("file_concurrency", file_concurrency)
            .field("defer_indexing", defer_indexing)
            .field("bulk_index_rebuild", bulk_index_rebuild)
            .field("reindex_since_margin_secs", reindex_since_margin_secs)
            .field("reindex_ids_max", reindex_ids_max)
            .field("disable_local_worker", disable_local_worker)
            .field("max_concurrent_per_tenant", max_concurrent_per_tenant)
            .field("max_concurrent_anonymous", max_concurrent_anonymous)
            .field(
                "max_queued_manifests_per_submission",
                max_queued_manifests_per_submission,
            )
            .field("batch_size", batch_size)
            .field("batch_writers", batch_writers)
            .field("max_line_bytes", max_line_bytes)
            .field("fetch_read_timeout_secs", fetch_read_timeout_secs)
            .field("manifest_fetch_timeout_secs", manifest_fetch_timeout_secs)
            .field("sizing_timeout_secs", sizing_timeout_secs)
            .field("max_attempts", max_attempts)
            .field(
                "encrypted_file_fetch_timeout_secs",
                encrypted_file_fetch_timeout_secs,
            )
            .field("failed_fetch_budget_secs", failed_fetch_budget_secs)
            .field("max_manifest_files", max_manifest_files)
            .field("max_manifest_secs", max_manifest_secs)
            .field("max_manifest_bytes", max_manifest_bytes)
            .field("max_encrypted_file_bytes", max_encrypted_file_bytes)
            .field("min_stream_bytes_per_sec", min_stream_bytes_per_sec)
            .field("min_stream_window_secs", min_stream_window_secs)
            .field(
                "encrypted_memory_budget_bytes",
                encrypted_memory_budget_bytes,
            )
            .field(
                "encrypted_memory_wait_timeout_secs",
                encrypted_memory_wait_timeout_secs,
            )
            .field("skip_unchanged", skip_unchanged)
            .field("index_queue", index_queue)
            .field("index_concurrency", index_concurrency)
            .field("index_coalesce", index_coalesce)
            .field("index_max_wait_secs", index_max_wait_secs)
            .field("index_page_bytes", index_page_bytes)
            .field("index_queue_bytes", index_queue_bytes)
            .field("index_in_flight_bytes", index_in_flight_bytes)
            .field("lease_duration_secs", lease_duration_secs)
            .field("heartbeat_interval_secs", heartbeat_interval_secs)
            .field("cleanup_interval_secs", cleanup_interval_secs)
            .field("block_concurrent_submission", block_concurrent_submission)
            .field("client_id", client_id)
            .field("private_key", &private_key.as_ref().map(|_| "[redacted]"))
            .field("signing_alg", signing_alg)
            .field(
                "decryption_key",
                &decryption_key.as_ref().map(|_| "[redacted]"),
            )
            .field("secrets_key", &secrets_key.as_ref().map(|_| "[redacted]"))
            .field("outbound_scope", outbound_scope)
            .field("trusted_providers", trusted_providers)
            .field("allow_private_networks", allow_private_networks)
            .field("provider_tenants", provider_tenants)
            .field("provider_clients", provider_clients)
            .field("submitters", submitters)
            .field(
                "allow_outbound_oauth_without_auth",
                allow_outbound_oauth_without_auth,
            )
            .field("retry_after_secs", retry_after_secs)
            .field("pre_ingest_retry_after_secs", pre_ingest_retry_after_secs)
            .field("manifest_page_size", manifest_page_size)
            .field("poll_rate_limit", poll_rate_limit)
            .field("poll_rate_window_secs", poll_rate_window_secs)
            .field("receipt_mode", receipt_mode)
            .field("record_changes", record_changes)
            .field("skip_null_purge_updates", skip_null_purge_updates)
            .field("chunked_purge", chunked_purge)
            .finish()
    }
}

impl Default for BulkSubmitConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            output_backend: "local-fs".to_string(),
            output_dir: None,
            s3_bucket: None,
            requires_access_token: "auto".to_string(),
            file_url_ttl_secs: 3600,
            output_ttl_secs: 86400,
            worker_concurrency: 2,
            file_concurrency: 1,
            disable_local_worker: false,
            defer_indexing: true,
            bulk_index_rebuild: false,
            reindex_since_margin_secs: 15 * 60,
            reindex_ids_max: 50_000,
            max_concurrent_per_tenant: 4,
            max_concurrent_anonymous: 16,
            max_queued_manifests_per_submission: 16,
            batch_size: 1000,
            batch_writers: 4,
            max_line_bytes: helios_persistence::core::bulk_submit::DEFAULT_MAX_LINE_BYTES,
            fetch_read_timeout_secs: 60,
            manifest_fetch_timeout_secs: 600,
            sizing_timeout_secs: 60,
            max_attempts:
                helios_persistence::core::bulk_submit_worker::DEFAULT_MAX_MANIFEST_ATTEMPTS,
            encrypted_file_fetch_timeout_secs: 600,
            failed_fetch_budget_secs:
                helios_persistence::core::bulk_submit_worker::DEFAULT_FAILED_FETCH_BUDGET.as_secs(),
            max_manifest_files:
                helios_persistence::core::bulk_submit_worker::DEFAULT_MAX_MANIFEST_FILES,
            max_manifest_secs: None,
            max_manifest_bytes: crate::bulk_submit_fetcher::DEFAULT_MAX_MANIFEST_BYTES,
            max_encrypted_file_bytes: crate::bulk_submit_fetcher::DEFAULT_MAX_ENCRYPTED_FILE_BYTES,
            min_stream_bytes_per_sec: crate::bulk_submit_fetcher::DEFAULT_MIN_STREAM_BYTES_PER_SEC,
            min_stream_window_secs: crate::bulk_submit_fetcher::DEFAULT_MIN_STREAM_WINDOW.as_secs(),
            encrypted_memory_budget_bytes: 0,
            encrypted_memory_wait_timeout_secs:
                crate::bulk_submit_fetcher::DEFAULT_ENCRYPTED_MEMORY_WAIT_TIMEOUT.as_secs(),
            skip_unchanged: false,
            index_queue: 16,
            index_concurrency: 4,
            index_coalesce: 4,
            index_max_wait_secs: 30,
            index_page_bytes: 32 * 1024 * 1024,
            index_queue_bytes: 64 * 1024 * 1024,
            index_in_flight_bytes: 32 * 1024 * 1024,
            lease_duration_secs: 60,
            heartbeat_interval_secs: 20,
            cleanup_interval_secs: 300,
            block_concurrent_submission: false,
            client_id: None,
            private_key: None,
            signing_alg: "ES384".to_string(),
            decryption_key: None,
            secrets_key: None,
            outbound_scope: "system/*.rs".to_string(),
            trusted_providers: Vec::new(),
            allow_private_networks: false,
            provider_tenants: Vec::new(),
            provider_clients: Vec::new(),
            submitters: Vec::new(),
            allow_outbound_oauth_without_auth: false,
            retry_after_secs: 120,
            pre_ingest_retry_after_secs: 10,
            manifest_page_size: 1000,
            // A client honouring the advertised Retry-After polls twice an
            // hour, so 10 polls a minute is far above any well-behaved cadence
            // and only bites on a hammering loop.
            poll_rate_limit: 10,
            poll_rate_window_secs: 60,
            receipt_mode: "all".to_string(),
            record_changes: true,
            skip_null_purge_updates: false,
            chunked_purge: false,
        }
    }
}

impl BulkSubmitConfig {
    /// Parses [`Self::receipt_mode`] into [`helios_persistence::core::BulkSubmitReceiptMode`],
    /// defaulting to `All` when invalid (callers invoke [`Self::validate`] at startup).
    pub fn parsed_receipt_mode(&self) -> helios_persistence::core::BulkSubmitReceiptMode {
        helios_persistence::core::BulkSubmitReceiptMode::from_env_value(&self.receipt_mode)
            .unwrap_or_default()
    }
}

/// The startup error for a set-but-removed `HFS_BULK_SUBMIT_INDEX_DURING_INGEST`,
/// or `None` when it is unset. `true`/`1` mapped to indexing during ingest, now
/// `HFS_BULK_SUBMIT_DEFER_INDEXING=false`; anything else mapped to the deferred
/// rebuild, now `=true` (the default). Split from `validate` so it is testable
/// without mutating the process environment (#1242).
fn removed_index_during_ingest_error(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    let equivalent = if matches!(raw.trim().to_ascii_lowercase().as_str(), "true" | "1") {
        "false"
    } else {
        "true"
    };
    Some(format!(
        "HFS_BULK_SUBMIT_INDEX_DURING_INGEST has been removed; set \
         HFS_BULK_SUBMIT_DEFER_INDEXING={equivalent} instead (it now selects the \
         index-during-ingest mechanism from the deployment)"
    ))
}

impl BulkSubmitConfig {
    /// Whether HFS has an outbound client identity to fetch protected
    /// provider files with: both `client_id` and `private_key` are set.
    pub fn outbound_oauth_configured(&self) -> bool {
        self.client_id.is_some() && self.private_key.is_some()
    }

    /// The encrypted-file memory budget in force: the configured one, or
    /// four times `max_encrypted_file_bytes` when it is `0`.
    pub fn effective_encrypted_memory_budget_bytes(&self) -> u64 {
        match self.encrypted_memory_budget_bytes {
            0 => crate::bulk_submit_fetcher::default_encrypted_memory_budget(
                self.max_encrypted_file_bytes,
            ),
            set => set,
        }
    }

    /// Whether the outbound client identity may be used given whether
    /// authentication is enabled.
    ///
    /// With authentication disabled the tenant of a request is whatever the
    /// caller sends, so any caller could have HFS fetch from a mapped
    /// tenant's Data Providers with its identity. That configuration is an
    /// error naming the opt-in unless `allow_outbound_oauth_without_auth` is
    /// set. Without an outbound identity there is nothing to refuse.
    pub fn check_outbound_oauth_auth(&self, auth_enabled: bool) -> Result<(), String> {
        if !self.outbound_oauth_configured()
            || auth_enabled
            || self.allow_outbound_oauth_without_auth
        {
            return Ok(());
        }
        Err(
            "HFS_BULK_SUBMIT_CLIENT_ID and HFS_BULK_SUBMIT_PRIVATE_KEY are set while \
             authentication is disabled (HFS_AUTH_ENABLED): any caller could name a tenant \
             mapped in HFS_BULK_SUBMIT_PROVIDER_TENANTS and have HFS fetch from that tenant's \
             Data Providers with its client identity. Enable authentication, unset the \
             outbound identity, or set HFS_BULK_SUBMIT_ALLOW_OUTBOUND_OAUTH_WITHOUT_AUTH=true \
             (local development and CI only)"
                .to_string(),
        )
    }

    /// The `Retry-After` to advertise while a submission is pre-ingest.
    ///
    /// Two clamps keep the configured value honest. It never exceeds
    /// [`Self::retry_after_secs`]: an operator who shortened the ingest-phase
    /// cadence did not mean for the pre-ingest phases to poll *slower*. And
    /// when poll rate limiting is on it never drops below one poll per
    /// `window / limit` seconds (rounded up), so a client that does exactly
    /// what the header says can never be answered with a `429` for it.
    pub fn effective_pre_ingest_retry_after_secs(&self) -> u64 {
        let mut secs = self.pre_ingest_retry_after_secs.min(self.retry_after_secs);
        if self.poll_rate_limit > 0 {
            let floor = self
                .poll_rate_window_secs
                .div_ceil(u64::from(self.poll_rate_limit));
            secs = secs.max(floor);
        }
        secs.max(1)
    }

    /// Returns the file fan-out this pod should actually use on `backend`.
    ///
    /// The configured [`Self::file_concurrency`] is honoured on every
    /// concurrent-writer backend. On SQLite file fan-out is not supported and
    /// the value is ignored: a manifest's batch writes queue behind one
    /// exclusive write lock, and past a single in-flight file the queued
    /// writers outlast `busy_timeout` and abort the ingest (#942). That is a
    /// correctness guard, not a tuning preference — an operator who asks for 8
    /// gets a slower import rather than a failed one.
    ///
    /// The result is always at least `1`, so a configured `0` still ingests.
    pub fn effective_file_concurrency(&self, backend: BackendKind) -> u32 {
        match backend {
            BackendKind::Sqlite => 1,
            _ => self.file_concurrency.max(1),
        }
    }

    /// The defaults for a deployment: [`Self::default`] with
    /// [`Self::defer_indexing`] `false` when `mode` offloads search to an
    /// Elasticsearch secondary (index batch by batch during the ingest) and
    /// `true` otherwise. `None` — the mode is unknown or invalid — keeps the
    /// primary-owns-search default.
    pub fn defaults_for(mode: Option<StorageBackendMode>) -> Self {
        Self {
            defer_indexing: !mode.is_some_and(StorageBackendMode::offloads_search),
            ..Self::default()
        }
    }

    /// Loads bulk-submit configuration from `HFS_BULK_SUBMIT_*` env vars over
    /// the primary-owns-search defaults ([`Self::default`]). The server
    /// resolves its defaults from the storage mode first
    /// ([`Self::from_env_with_defaults`]).
    pub fn from_env() -> Self {
        Self::from_env_with_defaults(Self::default())
    }

    /// Loads bulk-submit configuration from `HFS_BULK_SUBMIT_*` env vars,
    /// taking every unset variable from `d` (see [`Self::defaults_for`]). A
    /// value that cannot be read keeps its default;
    /// [`ServerConfig::try_from_env`] reports it.
    pub fn from_env_with_defaults(d: Self) -> Self {
        Self::read_env(&mut EnvSettings::default(), d)
    }

    fn read_env(env: &mut EnvSettings, d: Self) -> Self {
        Self {
            enabled: env.flag("HFS_BULK_SUBMIT_ENABLED", d.enabled),
            output_backend: env
                .string("HFS_BULK_SUBMIT_OUTPUT_BACKEND")
                .unwrap_or(d.output_backend),
            output_dir: env.string("HFS_BULK_SUBMIT_OUTPUT_DIR"),
            s3_bucket: env.string("HFS_BULK_SUBMIT_S3_BUCKET"),
            requires_access_token: env
                .string("HFS_BULK_SUBMIT_REQUIRES_ACCESS_TOKEN")
                .unwrap_or(d.requires_access_token),
            file_url_ttl_secs: env.u64("HFS_BULK_SUBMIT_FILE_URL_TTL", d.file_url_ttl_secs),
            output_ttl_secs: env.u64("HFS_BULK_SUBMIT_OUTPUT_TTL", d.output_ttl_secs),
            worker_concurrency: env.u32("HFS_BULK_SUBMIT_WORKER_CONCURRENCY", d.worker_concurrency),
            file_concurrency: env.u32("HFS_BULK_SUBMIT_FILE_CONCURRENCY", d.file_concurrency),
            defer_indexing: env.flag("HFS_BULK_SUBMIT_DEFER_INDEXING", d.defer_indexing),
            bulk_index_rebuild: env
                .flag("HFS_BULK_SUBMIT_BULK_INDEX_REBUILD", d.bulk_index_rebuild),
            reindex_since_margin_secs: env.u64(
                "HFS_BULK_SUBMIT_REINDEX_SINCE_MARGIN",
                d.reindex_since_margin_secs,
            ),
            reindex_ids_max: env.u64("HFS_BULK_SUBMIT_REINDEX_IDS_MAX", d.reindex_ids_max),
            disable_local_worker: env.flag(
                "HFS_BULK_SUBMIT_DISABLE_LOCAL_WORKER",
                d.disable_local_worker,
            ),
            max_concurrent_per_tenant: env.u32(
                "HFS_BULK_SUBMIT_MAX_CONCURRENT_PER_TENANT",
                d.max_concurrent_per_tenant,
            ),
            max_concurrent_anonymous: env.u32(
                "HFS_BULK_SUBMIT_MAX_CONCURRENT_ANONYMOUS",
                d.max_concurrent_anonymous,
            ),
            max_queued_manifests_per_submission: env.u32(
                "HFS_BULK_SUBMIT_MAX_QUEUED_MANIFESTS_PER_SUBMISSION",
                d.max_queued_manifests_per_submission,
            ),
            batch_size: env.u32("HFS_BULK_SUBMIT_BATCH_SIZE", d.batch_size),
            batch_writers: env.u32("HFS_BULK_SUBMIT_BATCH_WRITERS", d.batch_writers),
            max_line_bytes: env.u64("HFS_BULK_SUBMIT_MAX_LINE_BYTES", d.max_line_bytes),
            fetch_read_timeout_secs: env.u64(
                "HFS_BULK_SUBMIT_FETCH_READ_TIMEOUT",
                d.fetch_read_timeout_secs,
            ),
            manifest_fetch_timeout_secs: env.u64(
                "HFS_BULK_SUBMIT_MANIFEST_FETCH_TIMEOUT",
                d.manifest_fetch_timeout_secs,
            ),
            sizing_timeout_secs: env.u64("HFS_BULK_SUBMIT_SIZING_TIMEOUT", d.sizing_timeout_secs),
            max_attempts: env.u32("HFS_BULK_SUBMIT_MAX_ATTEMPTS", d.max_attempts),
            encrypted_file_fetch_timeout_secs: env.u64(
                "HFS_BULK_SUBMIT_ENCRYPTED_FILE_FETCH_TIMEOUT",
                d.encrypted_file_fetch_timeout_secs,
            ),
            failed_fetch_budget_secs: env.u64(
                "HFS_BULK_SUBMIT_FAILED_FETCH_BUDGET",
                d.failed_fetch_budget_secs,
            ),
            max_manifest_files: env.u64("HFS_BULK_SUBMIT_MAX_MANIFEST_FILES", d.max_manifest_files),
            max_manifest_secs: env.parsed(
                "HFS_BULK_SUBMIT_MAX_MANIFEST_SECS",
                d.max_manifest_secs,
                "a non-negative integer",
                |raw| raw.parse().ok().map(Some),
            ),
            max_manifest_bytes: env.u64("HFS_BULK_SUBMIT_MAX_MANIFEST_BYTES", d.max_manifest_bytes),
            max_encrypted_file_bytes: env.u64(
                "HFS_BULK_SUBMIT_MAX_ENCRYPTED_FILE_BYTES",
                d.max_encrypted_file_bytes,
            ),
            min_stream_bytes_per_sec: env.u64(
                "HFS_BULK_SUBMIT_MIN_STREAM_BYTES_PER_SEC",
                d.min_stream_bytes_per_sec,
            ),
            min_stream_window_secs: env.u64(
                "HFS_BULK_SUBMIT_MIN_STREAM_WINDOW",
                d.min_stream_window_secs,
            ),
            encrypted_memory_budget_bytes: env.u64(
                "HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_BUDGET_BYTES",
                d.encrypted_memory_budget_bytes,
            ),
            encrypted_memory_wait_timeout_secs: env.u64(
                "HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_WAIT_TIMEOUT",
                d.encrypted_memory_wait_timeout_secs,
            ),
            skip_unchanged: env.flag("HFS_BULK_SUBMIT_SKIP_UNCHANGED", d.skip_unchanged),
            index_queue: env.u32("HFS_BULK_SUBMIT_INDEX_QUEUE", d.index_queue),
            index_concurrency: env.u32("HFS_BULK_SUBMIT_INDEX_CONCURRENCY", d.index_concurrency),
            index_coalesce: env.u32("HFS_BULK_SUBMIT_INDEX_COALESCE", d.index_coalesce),
            index_max_wait_secs: env.u64("HFS_BULK_SUBMIT_INDEX_MAX_WAIT", d.index_max_wait_secs),
            index_page_bytes: env.u64("HFS_BULK_SUBMIT_INDEX_PAGE_BYTES", d.index_page_bytes),
            index_queue_bytes: env.u64("HFS_BULK_SUBMIT_INDEX_QUEUE_BYTES", d.index_queue_bytes),
            index_in_flight_bytes: env.u64(
                "HFS_BULK_SUBMIT_INDEX_IN_FLIGHT_BYTES",
                d.index_in_flight_bytes,
            ),
            lease_duration_secs: env.u64("HFS_BULK_SUBMIT_LEASE_DURATION", d.lease_duration_secs),
            heartbeat_interval_secs: env.u64(
                "HFS_BULK_SUBMIT_HEARTBEAT_INTERVAL",
                d.heartbeat_interval_secs,
            ),
            cleanup_interval_secs: env
                .u64("HFS_BULK_SUBMIT_CLEANUP_INTERVAL", d.cleanup_interval_secs),
            block_concurrent_submission: env.flag(
                "HFS_BULK_SUBMIT_BLOCK_CONCURRENT_SUBMISSION",
                d.block_concurrent_submission,
            ),
            client_id: env.string("HFS_BULK_SUBMIT_CLIENT_ID"),
            private_key: env.string("HFS_BULK_SUBMIT_PRIVATE_KEY"),
            signing_alg: env
                .string("HFS_BULK_SUBMIT_SIGNING_ALG")
                .unwrap_or(d.signing_alg),
            decryption_key: env
                .string("HFS_BULK_SUBMIT_DECRYPTION_KEY")
                .filter(|s| !s.trim().is_empty()),
            secrets_key: env
                .string("HFS_BULK_SUBMIT_SECRETS_KEY")
                .filter(|s| !s.trim().is_empty()),
            outbound_scope: env
                .string("HFS_BULK_SUBMIT_OUTBOUND_SCOPE")
                .unwrap_or(d.outbound_scope),
            trusted_providers: env
                .string("HFS_BULK_SUBMIT_TRUSTED_PROVIDERS")
                .map(|s| {
                    s.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or(d.trusted_providers),
            allow_private_networks: env.flag(
                "HFS_BULK_SUBMIT_ALLOW_PRIVATE_NETWORKS",
                d.allow_private_networks,
            ),
            provider_tenants: env
                .string("HFS_BULK_SUBMIT_PROVIDER_TENANTS")
                .map(|s| {
                    s.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or(d.provider_tenants),
            provider_clients: env
                .string("HFS_BULK_SUBMIT_PROVIDER_CLIENTS")
                .map(|s| {
                    s.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or(d.provider_clients),
            submitters: env
                .string("HFS_BULK_SUBMIT_SUBMITTERS")
                .map(|s| {
                    s.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or(d.submitters),
            allow_outbound_oauth_without_auth: env.flag(
                "HFS_BULK_SUBMIT_ALLOW_OUTBOUND_OAUTH_WITHOUT_AUTH",
                d.allow_outbound_oauth_without_auth,
            ),
            retry_after_secs: env.u64("HFS_BULK_SUBMIT_RETRY_AFTER", d.retry_after_secs),
            pre_ingest_retry_after_secs: env.u64(
                "HFS_BULK_SUBMIT_PRE_INGEST_RETRY_AFTER",
                d.pre_ingest_retry_after_secs,
            ),
            manifest_page_size: env.u32("HFS_BULK_SUBMIT_MANIFEST_PAGE_SIZE", d.manifest_page_size),
            poll_rate_limit: env.u32("HFS_BULK_SUBMIT_POLL_RATE_LIMIT", d.poll_rate_limit),
            poll_rate_window_secs: env
                .u64("HFS_BULK_SUBMIT_POLL_RATE_WINDOW", d.poll_rate_window_secs),
            receipt_mode: env
                .string("HFS_BULK_SUBMIT_RECEIPT_MODE")
                .unwrap_or(d.receipt_mode),
            record_changes: env.flag("HFS_BULK_SUBMIT_RECORD_CHANGES", d.record_changes),
            skip_null_purge_updates: env.flag(
                "HFS_BULK_SUBMIT_SKIP_NULL_PURGE_UPDATES",
                d.skip_null_purge_updates,
            ),
            chunked_purge: env.flag("HFS_BULK_SUBMIT_CHUNKED_PURGE", d.chunked_purge),
        }
    }

    /// Validates the bulk-submit configuration.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        // `HFS_BULK_SUBMIT_INDEX_DURING_INGEST` was folded into
        // `HFS_BULK_SUBMIT_DEFER_INDEXING` (#1242). Fail loudly rather than
        // ignore a value the operator set expecting an effect.
        if let Some(e) = removed_index_during_ingest_error(
            std::env::var("HFS_BULK_SUBMIT_INDEX_DURING_INGEST")
                .ok()
                .as_deref(),
        ) {
            errors.push(e);
        }
        if !matches!(self.output_backend.as_str(), "local-fs" | "s3") {
            errors.push(format!(
                "HFS_BULK_SUBMIT_OUTPUT_BACKEND '{}' invalid (expected local-fs|s3)",
                self.output_backend
            ));
        }
        if helios_persistence::core::BulkSubmitReceiptMode::from_env_value(&self.receipt_mode)
            .is_none()
        {
            errors.push(format!(
                "HFS_BULK_SUBMIT_RECEIPT_MODE '{}' invalid (expected all|errors_only)",
                self.receipt_mode
            ));
        }
        if self.output_backend == "s3" && self.s3_bucket.is_none() {
            errors.push("HFS_BULK_SUBMIT_S3_BUCKET is required when OUTPUT_BACKEND=s3".to_string());
        }
        if !matches!(
            self.requires_access_token.as_str(),
            "auto" | "true" | "false"
        ) {
            errors.push(format!(
                "HFS_BULK_SUBMIT_REQUIRES_ACCESS_TOKEN '{}' invalid (expected auto|true|false)",
                self.requires_access_token
            ));
        }
        if self.output_backend == "local-fs" && self.requires_access_token == "false" {
            errors.push(
                "HFS_BULK_SUBMIT_REQUIRES_ACCESS_TOKEN=false is invalid with OUTPUT_BACKEND=local-fs"
                    .to_string(),
            );
        }
        if !matches!(self.signing_alg.as_str(), "ES384" | "RS384") {
            errors.push(format!(
                "HFS_BULK_SUBMIT_SIGNING_ALG '{}' invalid (expected ES384|RS384)",
                self.signing_alg
            ));
        }
        if self.worker_concurrency == 0 {
            errors.push("HFS_BULK_SUBMIT_WORKER_CONCURRENCY must be >= 1".to_string());
        }
        if self.max_concurrent_per_tenant == 0 {
            errors.push("HFS_BULK_SUBMIT_MAX_CONCURRENT_PER_TENANT must be >= 1".to_string());
        }
        if self.max_concurrent_anonymous == 0 {
            errors.push("HFS_BULK_SUBMIT_MAX_CONCURRENT_ANONYMOUS must be >= 1".to_string());
        }
        if self.max_queued_manifests_per_submission == 0 {
            errors.push(
                "HFS_BULK_SUBMIT_MAX_QUEUED_MANIFESTS_PER_SUBMISSION must be >= 1".to_string(),
            );
        }
        if self.batch_size == 0 {
            errors.push("HFS_BULK_SUBMIT_BATCH_SIZE must be >= 1".to_string());
        }
        if self.batch_writers == 0 {
            errors.push("HFS_BULK_SUBMIT_BATCH_WRITERS must be >= 1".to_string());
        }
        if self.max_line_bytes == 0 {
            errors.push("HFS_BULK_SUBMIT_MAX_LINE_BYTES must be > 0".to_string());
        }
        if self.fetch_read_timeout_secs == 0 {
            errors.push("HFS_BULK_SUBMIT_FETCH_READ_TIMEOUT must be > 0".to_string());
        }
        if self.manifest_fetch_timeout_secs == 0 {
            errors.push("HFS_BULK_SUBMIT_MANIFEST_FETCH_TIMEOUT must be > 0".to_string());
        }
        if self.sizing_timeout_secs == 0 {
            errors.push("HFS_BULK_SUBMIT_SIZING_TIMEOUT must be > 0".to_string());
        }
        if self.max_attempts == 0 {
            errors.push("HFS_BULK_SUBMIT_MAX_ATTEMPTS must be >= 1".to_string());
        }
        if self.encrypted_file_fetch_timeout_secs == 0 {
            errors.push("HFS_BULK_SUBMIT_ENCRYPTED_FILE_FETCH_TIMEOUT must be > 0".to_string());
        }
        if self.failed_fetch_budget_secs == 0 {
            errors.push("HFS_BULK_SUBMIT_FAILED_FETCH_BUDGET must be > 0".to_string());
        }
        if self.max_manifest_files == 0 {
            errors.push("HFS_BULK_SUBMIT_MAX_MANIFEST_FILES must be >= 1".to_string());
        }
        if self.max_manifest_secs == Some(0) {
            errors.push(
                "HFS_BULK_SUBMIT_MAX_MANIFEST_SECS must be > 0; leave it unset for no ceiling"
                    .to_string(),
            );
        }
        if self.max_manifest_bytes == 0 {
            errors.push("HFS_BULK_SUBMIT_MAX_MANIFEST_BYTES must be > 0".to_string());
        }
        if self.max_encrypted_file_bytes == 0 {
            errors.push("HFS_BULK_SUBMIT_MAX_ENCRYPTED_FILE_BYTES must be > 0".to_string());
        }
        if self.min_stream_window_secs == 0 {
            errors.push(
                "HFS_BULK_SUBMIT_MIN_STREAM_WINDOW must be > 0 \
                 (set HFS_BULK_SUBMIT_MIN_STREAM_BYTES_PER_SEC=0 to turn the floor off)"
                    .to_string(),
            );
        }
        let smallest_budget = crate::bulk_submit_fetcher::default_encrypted_memory_budget(
            self.max_encrypted_file_bytes,
        );
        if self.encrypted_memory_budget_bytes != 0
            && self.encrypted_memory_budget_bytes < smallest_budget
        {
            errors.push(format!(
                "HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_BUDGET_BYTES must be 0 or at least {smallest_budget}, \
                 four times HFS_BULK_SUBMIT_MAX_ENCRYPTED_FILE_BYTES: lower that ceiling to \
                 lower the budget"
            ));
        }
        if self.encrypted_memory_wait_timeout_secs == 0 {
            errors.push("HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_WAIT_TIMEOUT must be > 0".to_string());
        }
        if self.index_queue == 0 {
            errors.push("HFS_BULK_SUBMIT_INDEX_QUEUE must be >= 1".to_string());
        }
        if self.index_concurrency == 0 {
            errors.push("HFS_BULK_SUBMIT_INDEX_CONCURRENCY must be >= 1".to_string());
        }
        if self.index_coalesce == 0 {
            errors.push("HFS_BULK_SUBMIT_INDEX_COALESCE must be >= 1".to_string());
        }
        if self.index_max_wait_secs == 0 {
            errors.push("HFS_BULK_SUBMIT_INDEX_MAX_WAIT must be > 0".to_string());
        }
        if self.heartbeat_interval_secs == 0 {
            errors.push("HFS_BULK_SUBMIT_HEARTBEAT_INTERVAL must be > 0".to_string());
        }
        if self.lease_duration_secs <= self.heartbeat_interval_secs {
            errors.push(
                "HFS_BULK_SUBMIT_LEASE_DURATION must be greater than HEARTBEAT_INTERVAL"
                    .to_string(),
            );
        }
        if self.cleanup_interval_secs == 0 {
            errors.push("HFS_BULK_SUBMIT_CLEANUP_INTERVAL must be > 0".to_string());
        }
        if self.poll_rate_limit > 0 && self.poll_rate_window_secs == 0 {
            errors.push(
                "HFS_BULK_SUBMIT_POLL_RATE_WINDOW must be > 0 when POLL_RATE_LIMIT is set"
                    .to_string(),
            );
        }
        if let Some(material) = &self.decryption_key {
            // Fail at startup rather than mid-submission on an unusable key.
            if let Err(e) = crate::jwe::load_private_keys(material) {
                errors.push(format!("HFS_BULK_SUBMIT_DECRYPTION_KEY is invalid: {e}"));
            }
        }
        if let Some(material) = &self.secrets_key {
            if let Err(e) =
                helios_persistence::core::bulk_submit_secrets::SecretsKey::from_material(material)
            {
                errors.push(format!("HFS_BULK_SUBMIT_SECRETS_KEY {e}"));
            }
        }
        if let Err(e) = crate::bulk_submit_oauth::TrustedProviders::parse(&self.trusted_providers) {
            errors.push(format!("HFS_BULK_SUBMIT_TRUSTED_PROVIDERS is invalid: {e}"));
        }
        if let Err(e) = crate::bulk_submit_oauth::ProviderTenants::parse(&self.provider_tenants) {
            errors.push(format!("HFS_BULK_SUBMIT_PROVIDER_TENANTS is invalid: {e}"));
        }
        if let Err(e) = crate::bulk_submit_oauth::ProviderClients::parse(&self.provider_clients) {
            errors.push(format!("HFS_BULK_SUBMIT_PROVIDER_CLIENTS is invalid: {e}"));
        }
        if let Err(e) = crate::bulk_submit_submitters::SubmitterClients::parse(&self.submitters) {
            errors.push(format!("HFS_BULK_SUBMIT_SUBMITTERS is invalid: {e}"));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

/// Upper bound, in seconds, for `HFS_SOF_PEEK_MAX_WAIT_SECS` (one hour).
///
/// A peek deadline is `Instant::now() + wait`. The bound keeps that sum far
/// from overflow on every platform, and no preview is meant to wait longer.
pub const SOF_PEEK_MAX_WAIT_SECS_LIMIT: u64 = 3600;

/// Server configuration for the FHIR REST API.
///
/// This struct can be constructed from environment variables using [`ServerConfig::from_env`],
/// from command line arguments using [`ServerConfig::parse`], or programmatically.
// `Debug` is hand-written below: it redacts credentials (#2149).
#[derive(Clone, Parser)]
// `long_about = None` keeps `--help` on the one-line `about`: clap would
// otherwise print this struct's Rust doc comment (a note about constructors
// that means nothing to an operator) at the top of the help text.
#[command(name = "hfs", long_about = None)]
#[command(about = "Helios FHIR Server — FHIR RESTful API")]
// `-V`/`--version` prints `hfs <version> (git <sha>)` — the only way to
// identify a downloaded release binary (#992). The string is assembled at
// compile time in `build_info`.
#[command(version = crate::build_info::VERSION_STRING)]
pub struct ServerConfig {
    /// Port to listen on.
    #[arg(short, long, env = "HFS_SERVER_PORT", default_value = "8080")]
    pub port: u16,

    /// Host address to bind to.
    #[arg(long, env = "HFS_SERVER_HOST", default_value = "127.0.0.1")]
    pub host: String,

    /// Host names requests may be addressed to (comma-separated, or * for
    /// any).
    ///
    /// A request whose `Host` header names another host is refused with 421,
    /// which is what stops a web page from reaching a loopback-only server
    /// through DNS rebinding. Ports are not compared. Left empty, the check
    /// applies only when `host` is a loopback address, and then allows the
    /// loopback names and the host of `base_url`; any other bind is not
    /// checked. The loopback names and the host of `base_url` stay allowed
    /// when names are listed.
    #[arg(long, env = "HFS_ALLOWED_HOSTS", default_value = "")]
    pub allowed_hosts: String,

    /// Log level (error, warn, info, debug, trace).
    #[arg(long, env = "HFS_LOG_LEVEL", default_value = "info")]
    pub log_level: String,

    /// Maximum request body size in bytes.
    ///
    /// For requests sent with `Content-Encoding`, the limit applies to the
    /// *decompressed* body, so a small highly-compressed payload cannot
    /// bypass it.
    ///
    /// The 128 MiB default sits well above the largest per-patient Synthea
    /// Bundle measured in #1662 (69.4 MiB as Synthea writes it, p99 38.2 MiB);
    /// the old 10 MiB rejected about one patient in eleven. A batch or
    /// transaction body is held in memory and parsed whole, so a request near
    /// the limit can take a few GiB of RAM: lower it on small hosts.
    ///
    /// Such a bundle also takes minutes to process (the largest Synthea
    /// patient, 27,056 entries, took about 2 minutes on a release build with
    /// SQLite), and `request_timeout` can answer 408 before it finishes:
    /// raise `HFS_REQUEST_TIMEOUT` with it.
    #[arg(long, env = "HFS_MAX_BODY_SIZE", default_value = "134217728")]
    pub max_body_size: usize,

    /// Request timeout in seconds.
    ///
    /// It bounds the time to the response head. A `$sql-run` (ViewDefinition
    /// subject) that streams its result is ended, as an aborted body, when
    /// the body is not complete this long after the request started, so the
    /// limit covers the whole streamed run. It is also ended when the client
    /// takes nothing of the body for this long. A client that reads steadily but
    /// slowly is ended as well: the limit is on how long the server waits to
    /// hand over the next part of the body (on loopback at the default, a
    /// reader at 30 kB/s was ended and one at 60 kB/s was not).
    #[arg(long, env = "HFS_REQUEST_TIMEOUT", default_value = "30")]
    pub request_timeout: u64,

    /// Ceiling on how many entries of one `batch` Bundle execute concurrently.
    ///
    /// The effective bound is the storage backend's own
    /// [`bulk_write_concurrency`] capped by this value: it can lower what a
    /// backend declared it tolerates, never raise it. Raising a backend's
    /// tolerance is a backend setting (connection pool size, for instance).
    /// A composite reports its primary's value, raised to at least 8 when it
    /// syncs search synchronously.
    ///
    /// This exists to keep a large batch inside `request_timeout`: entries run
    /// sequentially at a bound of 1, so wall clock is the sum of every entry's
    /// storage round trips.
    ///
    /// [`bulk_write_concurrency`]: helios_persistence::core::ResourceStorage::bulk_write_concurrency
    #[arg(long, env = "HFS_BATCH_MAX_CONCURRENCY", default_value = "16")]
    pub batch_max_concurrency: usize,

    /// Enable CORS.
    #[arg(long, env = "HFS_ENABLE_CORS", default_value = "true")]
    pub enable_cors: bool,

    /// Allowed CORS origins (comma-separated, or * for all).
    #[arg(long, env = "HFS_CORS_ORIGINS", default_value = "*")]
    pub cors_origins: String,

    /// Allowed CORS methods (comma-separated, or * for all).
    #[arg(
        long,
        env = "HFS_CORS_METHODS",
        default_value = "GET,POST,PUT,PATCH,DELETE,OPTIONS"
    )]
    pub cors_methods: String,

    /// Allowed CORS headers (comma-separated, or * for all).
    #[arg(
        long,
        env = "HFS_CORS_HEADERS",
        default_value = "Content-Type,Authorization,Accept,If-Match,If-None-Match,If-None-Exist,If-Modified-Since,Prefer,X-Tenant-ID,Content-Encoding"
    )]
    pub cors_headers: String,

    /// Default tenant ID for requests without X-Tenant-ID header.
    #[arg(long, env = "HFS_DEFAULT_TENANT", default_value = "default")]
    pub default_tenant: String,

    /// Base URL for the server (used in Location headers and Bundle links).
    #[arg(
        long,
        env = "HFS_BASE_URL",
        default_value = "http://localhost:8080",
        value_parser = parse_public_base_url_arg
    )]
    pub base_url: String,

    /// Build the links in a response from the address the request came in on,
    /// keeping the path of `HFS_BASE_URL`. Off: every link uses `HFS_BASE_URL`.
    ///
    /// The address is the `Host` header. `X-Forwarded-Proto`, `-Host` and
    /// `-Port` replace it only when the connection comes from a proxy listed
    /// in `HFS_TRUSTED_PROXIES`. The resulting host must be a loopback name,
    /// the host of `HFS_BASE_URL` or a name in `HFS_ALLOWED_HOSTS` (`*` for
    /// any), on every bind address; a request that names any other host gets
    /// `HFS_BASE_URL` links.
    #[arg(long, env = "HFS_PUBLIC_URL_FROM_REQUEST", default_value = "false")]
    pub public_url_from_request: bool,

    /// Database connection string.
    #[arg(long, env = "HFS_DATABASE_URL", hide_env_values = true)]
    pub database_url: Option<String>,

    /// Enable request ID tracking.
    #[arg(long, env = "HFS_ENABLE_REQUEST_ID", default_value = "true")]
    pub enable_request_id: bool,

    /// Return deleted resources with 410 Gone instead of 404 Not Found.
    #[arg(long, env = "HFS_RETURN_GONE", default_value = "true")]
    pub return_gone: bool,

    /// Enable versioning (ETag support).
    #[arg(long, env = "HFS_ENABLE_VERSIONING", default_value = "true")]
    pub enable_versioning: bool,

    /// Require If-Match header for updates and deletes.
    ///
    /// Honored by `PUT` and by `DELETE` (issue #312 — before that, deletes were
    /// exempt, so a deployment that had opted into mandatory preconditions still
    /// got unconditional deletes). `PATCH` does not yet consult it.
    #[arg(long, env = "HFS_REQUIRE_IF_MATCH", default_value = "false")]
    pub require_if_match: bool,

    /// For which resource types a `PUT` may create a resource (update as
    /// create): `true` (every type, the default), `false` (none),
    /// `only:Type,Type` or `except:Type,Type`.
    ///
    /// Where it is not allowed, a `PUT` that finds no current resource to
    /// update answers `405 Method Not Allowed` and `/metadata` reports
    /// `updateCreate: false` for the type, so only the server assigns ids.
    /// See [`UpdateCreatePolicy`].
    #[arg(long, env = "HFS_UPDATE_CREATE", default_value = "true")]
    pub update_create: UpdateCreatePolicy,

    /// Default FHIR version for operations that need it before request parsing
    /// (e.g., tenant resolution, resource type detection).
    ///
    /// Defaults to R4. A build without the `R4` feature has no R4 to fall back
    /// to: with a single enabled version that version is the default
    /// (`FhirVersion::default_enabled()`; a literal "R4" default failed to
    /// parse in such builds, #2064), and with several there is no default, so
    /// `hfs` refuses to start unless this is set
    /// ([`ServerConfig::implicit_default_fhir_version_error`]). R5/R6 builds
    /// always include R4B, so they must set it.
    #[arg(
        long,
        env = "HFS_DEFAULT_FHIR_VERSION",
        value_enum,
        default_value_t = FhirVersion::default_enabled()
    )]
    pub default_fhir_version: FhirVersion,

    /// Directory containing FHIR data files (e.g., search-parameters-r4.json).
    /// Defaults to ./data or the directory containing the executable.
    #[arg(long, env = "HFS_DATA_DIR")]
    pub data_dir: Option<PathBuf>,

    /// Seconds between refreshes of the in-memory SearchParameter registry
    /// from storage (#235). In a cluster, a SearchParameter POSTed to one
    /// node becomes visible to the others within this interval: deliberate
    /// eventual consistency, trading propagation latency for not hitting the
    /// database on every search. `0` disables the periodic refresh.
    #[arg(long, env = "HFS_SEARCH_PARAM_CACHE_TTL", default_value = "3600")]
    pub search_param_cache_ttl: u64,

    /// Default page size for search results.
    #[arg(long, env = "HFS_DEFAULT_PAGE_SIZE", default_value = "20")]
    pub default_page_size: usize,

    /// Maximum page size for search results.
    #[arg(long, env = "HFS_MAX_PAGE_SIZE", default_value = "1000")]
    pub max_page_size: usize,

    /// Ceiling on `match` entries returned by an unpaged `Patient/$everything`
    /// (no `_count`). When reached, the response switches to paged mode and
    /// carries a `next` link plus an informational `OperationOutcome`.
    #[arg(long, env = "HFS_EVERYTHING_MAX_UNPAGED", default_value = "10000")]
    pub everything_max_unpaged: usize,

    /// Storage backend mode: sqlite (default), sqlite-elasticsearch, postgres,
    /// postgres-elasticsearch, mongodb, mongodb-elasticsearch, s3, or s3-elasticsearch.
    #[arg(long, env = "HFS_STORAGE_BACKEND", default_value = "sqlite")]
    pub storage_backend: String,

    /// Elasticsearch node URLs (comma-separated).
    /// Used when storage_backend is sqlite-elasticsearch, postgres-elasticsearch,
    /// or mongodb-elasticsearch.
    #[arg(
        long,
        env = "HFS_ELASTICSEARCH_NODES",
        default_value = "http://localhost:9200",
        hide_env_values = true
    )]
    pub elasticsearch_nodes: String,

    /// Elasticsearch index name prefix.
    #[arg(long, env = "HFS_ELASTICSEARCH_INDEX_PREFIX", default_value = "hfs")]
    pub elasticsearch_index_prefix: String,

    /// Elasticsearch basic auth username (optional).
    #[arg(long, env = "HFS_ELASTICSEARCH_USERNAME")]
    pub elasticsearch_username: Option<String>,

    /// Elasticsearch basic auth password (optional).
    #[arg(long, env = "HFS_ELASTICSEARCH_PASSWORD", hide_env_values = true)]
    pub elasticsearch_password: Option<String>,

    /// Elasticsearch index refresh interval (e.g. "1s", "200ms", "-1" to disable
    /// periodic refresh). Controls how quickly indexed documents become
    /// searchable when no per-write refresh is requested. Set on new indices
    /// when they are created and applied to existing indices at startup. With
    /// `HFS_ELASTICSEARCH_WRITE_REFRESH=wait_for` it is the wait of every write.
    #[arg(long, env = "HFS_ELASTICSEARCH_REFRESH_INTERVAL", default_value = "1s")]
    pub elasticsearch_refresh_interval: String,

    /// Refresh behavior applied to Elasticsearch index/delete operations:
    /// "false" (no per-write refresh), "wait_for" (block each write until the
    /// affected shards refresh, giving read-after-write search visibility), or
    /// "true" (force a refresh per write).
    #[arg(long, env = "HFS_ELASTICSEARCH_WRITE_REFRESH", default_value = "false")]
    pub elasticsearch_write_refresh: String,

    /// Maximum nested objects one Elasticsearch document may contain, summed
    /// across every nested search-parameter field. Elasticsearch's default of
    /// 10000 rejects larger documents outright, leaving those resources stored
    /// but unsearchable (#1050). New indices take the value from the index
    /// template; existing indices below it are raised at startup (the setting
    /// is dynamic, so no reindex of already-indexed resources is needed).
    #[arg(
        long,
        env = "HFS_ELASTICSEARCH_NESTED_OBJECTS_LIMIT",
        default_value = "50000"
    )]
    pub elasticsearch_nested_objects_limit: u32,

    /// Most values one Elasticsearch `terms` query may carry
    /// (`index.max_terms_count`). A chained or `_has` search whose terminal
    /// hop resolved more ids than this is sent as several `terms` clauses of
    /// at most this many values each (#1548). Written into the index template
    /// for new indices.
    #[arg(
        long,
        env = "HFS_ELASTICSEARCH_MAX_TERMS_COUNT",
        default_value = "65536"
    )]
    pub elasticsearch_max_terms_count: u32,

    /// Per-request timeout, in milliseconds, of the Elasticsearch HTTP client.
    /// Applies to every request, including each `_bulk` request of a rebuild;
    /// a request that outlives it fails as a transient error (#1125).
    #[arg(
        long,
        env = "HFS_ELASTICSEARCH_REQUEST_TIMEOUT_MS",
        default_value = "30000"
    )]
    pub elasticsearch_request_timeout_ms: u64,

    /// Upper bound, in bytes, on the documents one Elasticsearch `_bulk`
    /// request carries, on top of the per-request operation count. Keeps a page
    /// of large resources (Synthea `Provenance` averages ~108 KB) from becoming
    /// one oversized request that outlives the client timeout (#1125). A single
    /// document larger than the cap is still sent, alone.
    #[arg(
        long,
        env = "HFS_ELASTICSEARCH_BULK_MAX_BYTES",
        default_value = "10485760"
    )]
    pub elasticsearch_bulk_max_bytes: usize,

    /// How many Elasticsearch `_bulk` requests of one page are in flight at
    /// once. The page is cut into this many requests (at most one
    /// per 250 operations), so the setting is what goes out: `4` (the default)
    /// sends a 1,000-resource page as four concurrent requests of 250, `1`
    /// as two sequential requests of 500, as every release before #1749
    /// did. Splitting after a `413` or a timeout, and `429` back-off, stay
    /// sequential within the request that caused them.
    #[arg(long, env = "HFS_ELASTICSEARCH_BULK_CONCURRENCY", default_value = "4")]
    pub elasticsearch_bulk_concurrency: usize,

    /// Most contained-document sweeps (the `_delete_by_query` that removes a
    /// container's stale `contained[]` documents) in flight at once. `0` (the
    /// default) keeps the built-in 16. Each sweep opens a scroll context on
    /// every shard it visits and Elasticsearch allows 500 in all
    /// (`search.max_open_scroll_context`); a burst beyond that is answered
    /// `429 too_many_scroll_contexts`.
    #[arg(
        long,
        env = "HFS_ELASTICSEARCH_CONTAINED_SWEEP_CONCURRENCY",
        default_value = "0"
    )]
    pub elasticsearch_contained_sweep_concurrency: usize,

    /// Refresh behavior for `$reindex`, the deferred post-import rebuild and
    /// the index-during-ingest sink: "false", "wait_for" or "true". Unset
    /// means no per-request refresh on those bulk writes, whatever
    /// `HFS_ELASTICSEARCH_WRITE_REFRESH` says: inheriting `wait_for` put one
    /// `refresh_interval` wait on every `_bulk` request (#1749).
    #[arg(long, env = "HFS_ELASTICSEARCH_REINDEX_REFRESH")]
    pub elasticsearch_reindex_refresh: Option<String>,

    /// Threads that extract search values for one Elasticsearch `$reindex`
    /// page (the composite deployments' rebuild and the index-during-ingest
    /// sink). `0` (the default) uses cores − 1, clamped to 1–16; `1`
    /// extracts on the page's own thread, as before #1250; an explicit value
    /// is capped at 64.
    #[arg(
        long,
        env = "HFS_ELASTICSEARCH_REINDEX_PREPARE_THREADS",
        default_value = "0"
    )]
    pub elasticsearch_reindex_prepare_threads: usize,

    /// Page size of the automatic search-index rebuild that runs after a
    /// deferred-indexing bulk import. `POST $reindex` keeps its own
    /// `batchSize` parameter.
    #[arg(long, env = "HFS_REINDEX_BATCH_SIZE", default_value = "1000")]
    pub reindex_batch_size: u32,

    /// Byte cap of one page of the automatic rebuild, on top of
    /// `HFS_REINDEX_BATCH_SIZE`. `0` means count only; with a cap set, a page
    /// of ~108 KB `Provenance` resources stays near the cap instead of
    /// holding ~108 MB in memory (#1125). Honoured by the SQLite source (a
    /// page may exceed the cap by one resource) and by the PostgreSQL and
    /// MongoDB sources (a page never exceeds the cap unless it holds a single
    /// resource, #1499); the Elasticsearch and S3 sources page by count only.
    /// Defaults to 32 MiB so an automatic rebuild is bounded even when an
    /// operator never sets it; `ReindexRequest` and `AutomaticRunOptions`
    /// keep a library default of `0`, so manual `$reindex` is unchanged.
    #[arg(long, env = "HFS_REINDEX_BATCH_BYTES", default_value = "33554432")]
    pub reindex_batch_bytes: u64,

    /// Page streams per resource type of the automatic search-index rebuild:
    /// how many id ranges of a type are fetched and written at once. `auto`
    /// (the default) is half the cores, at most 8; `1` keeps one serial page
    /// loop. Every writer caps it — SQLite's single writer always runs one
    /// stream, standalone PostgreSQL at most its reindex width, MongoDB at
    /// most 8 (and its pool), Elasticsearch 8. Manual `POST $reindex` runs
    /// use `auto`. Measured on the 72k mix (deferred bulk submit, rebuild
    /// only): MongoDB 17.2 s → 7.3 s, mongo-es 13.5 s → 6.4 s, pg-es
    /// 13.3 s → 5.8 s, sqlite-es 12.2 s → 6.3–8.9 s, standalone PostgreSQL
    /// 9.6 s → 7.9 s on top of the reindex width; 300k pg-es 56 s → 12 s.
    #[arg(
        long,
        env = "HFS_REINDEX_STREAMS",
        default_value = "auto",
        value_parser = parse_auto_or_count
    )]
    pub reindex_streams: u32,

    /// Concurrent write groups of the PostgreSQL search-index rebuild on the
    /// standalone `postgres` backend (`with_reindex_concurrency`): how many
    /// 128-resource groups of a page are in flight at once. `auto` (the
    /// default) is a quarter of the connection pool, at most 8 (and at least
    /// 1; pools of 32 and more reach 8); an explicit value is capped by the
    /// pool. Measured on the 72k mix with one page stream: width 1 27.1 s,
    /// width 8 9.6 s. Before this setting the width followed
    /// `HFS_BULK_SUBMIT_FILE_CONCURRENCY`, which left it at 1 on every default
    /// deployment. Ignored on composites (pg-es), where
    /// PostgreSQL is not a rebuild writer.
    #[arg(
        long,
        env = "HFS_POSTGRES_REINDEX_WIDTH",
        default_value = "auto",
        value_parser = parse_auto_or_count
    )]
    pub postgres_reindex_width: u32,

    /// Whether the search-index rebuild fetches the next page from the
    /// primary while the current one is written (`true`, the default), or
    /// keeps the strictly serial fetch → write loop (`false`). Applies to
    /// `POST $reindex` and the automatic post-import rebuild alike, on every
    /// backend whose source allows the overlap: standalone SQLite,
    /// PostgreSQL and MongoDB, whose page read touches only stored resources
    /// that no page write changes; `mongo-es` (id phase); and `sqlite-es`,
    /// `postgres-es` and `s3-es`, where search is offloaded so the page read
    /// and the Elasticsearch write touch disjoint stores (#1250).
    /// `HFS_MONGODB_REINDEX_PREFETCH` stays the MongoDB-specific switch
    /// underneath.
    #[arg(
        long,
        env = "HFS_REINDEX_PREFETCH",
        default_value = "true",
        action = clap::ArgAction::Set,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    pub reindex_prefetch: bool,

    /// Enable SQL-on-FHIR operations ($sql-run, $sql-export).
    /// When enabled, the configured storage backend MUST provide an in-DB
    /// SOF runner (sqlite or postgres) — there is no in-process fallback.
    #[arg(long, env = "HFS_SOF_ENABLED", default_value = "true")]
    pub sof_enabled: bool,

    /// Mount the web UI at `/ui` and run its dashboard's background work.
    ///
    /// On by default. Headless deployments (behind an API gateway, or anywhere
    /// an HTML surface should not listen at all) opt out with
    /// `HFS_UI_ENABLED=false`; `/ui` and everything under it then answer
    /// `404` + OperationOutcome rather than falling through to the FHIR
    /// router, and the Home dashboard performs no startup seed or background
    /// reconcile storage reads. This replaces the former `headless` *build*
    /// feature, which was a negative Cargo feature and so was tripped
    /// accidentally by `--all-features` (see issue #975).
    ///
    /// A `hfs` binary built without the `ui` feature normalizes this flag to
    /// `false`: `/ui` always answers `404`, and dashboard background work is
    /// skipped. The shared REST configuration's default remains `true`.
    #[arg(long, env = "HFS_UI_ENABLED", default_value = "true")]
    pub ui_enabled: bool,

    /// Seconds between the web UI dashboard's background reconcile passes
    /// (#1078). Used only when the web UI is served.
    ///
    /// Each pass re-reads the per-type totals of the tenants that are due and
    /// re-seeds their charted history, so the dashboard's in-memory counters
    /// converge on storage. A tenant's totals query is additionally held back
    /// to a small duty cycle of its own duration, so a short interval does not
    /// by itself make a large store scan more often; it is also how soon a
    /// failed seed is retried. Must be greater than 0.
    #[arg(long, env = "HFS_DASHBOARD_RECONCILE_SECS", default_value = "30")]
    pub dashboard_reconcile_interval_secs: u64,

    /// Seconds between two refreshes of a web UI Home dashboard whose figures
    /// are still moving — approximate, or with an import running (#1078).
    ///
    /// The refresh re-reads the in-memory counter snapshot, never storage, so
    /// a short cadence adds no storage load. Must be greater than 0 and not
    /// greater than [`Self::dashboard_idle_refresh_secs`].
    #[arg(long, env = "HFS_DASHBOARD_REFRESH_SECS", default_value = "5")]
    pub dashboard_refresh_secs: u64,

    /// Seconds between two watch ticks of a web UI Home dashboard whose
    /// figures are settled — exact, and no import running (#1078).
    ///
    /// The watch is how a tab opened before an import starts notices it
    /// without a reload; a tick whose figures did not change is answered
    /// `204` and swaps nothing. Must be greater than 0 and at least
    /// [`Self::dashboard_refresh_secs`]: a settled page never polls faster
    /// than a moving one.
    #[arg(long, env = "HFS_DASHBOARD_IDLE_REFRESH_SECS", default_value = "10")]
    pub dashboard_idle_refresh_secs: u64,

    /// Natural-language search master switch. When false the feature is
    /// completely off: the endpoint 404s and the UI renders nothing.
    #[arg(long, env = "HFS_NL_SEARCH_ENABLED", default_value = "true")]
    pub nl_search_enabled: bool,

    /// LLM provider API key for natural-language search. Present makes the
    /// feature functional; absent (with the switch on) leaves the UI in an
    /// advertise/setup state and the endpoint non-functional.
    #[arg(long, env = "HFS_NL_SEARCH_API_KEY", hide_env_values = true)]
    pub nl_search_api_key: Option<String>,

    /// LLM model id used for query translation.
    #[arg(long, env = "HFS_NL_SEARCH_MODEL", default_value = "claude-opus-4-8")]
    pub nl_search_model: String,

    /// LLM endpoint base URL, for self-hosted or proxied deployments.
    #[arg(
        long,
        env = "HFS_NL_SEARCH_BASE_URL",
        default_value = "https://api.anthropic.com",
        hide_env_values = true
    )]
    pub nl_search_base_url: String,

    /// Natural-language search requests allowed per window, per
    /// authenticated user/tenant (per IP when unauthenticated).
    #[arg(long, env = "HFS_NL_SEARCH_RATE_LIMIT", default_value = "10")]
    pub nl_search_rate_limit: u32,

    /// Rate-limit window size in seconds.
    #[arg(long, env = "HFS_NL_SEARCH_RATE_WINDOW_SECS", default_value = "60")]
    pub nl_search_rate_window_secs: u64,

    /// Requests per key per UTC day — a backstop against a slow-drip abuser
    /// who stays under the per-window limit.
    #[arg(long, env = "HFS_NL_SEARCH_DAILY_LIMIT", default_value = "200")]
    pub nl_search_daily_limit: u32,

    /// LLM calls natural-language search may make per UTC day for the whole
    /// server, whatever key each request is counted under. Every call to the
    /// provider counts, including the one retry after an unusable translation.
    /// `0` disables the ceiling.
    #[arg(
        long,
        env = "HFS_NL_SEARCH_GLOBAL_DAILY_LIMIT",
        default_value = "10000"
    )]
    pub nl_search_global_daily_limit: u32,

    /// Maximum accepted natural-language input length, in characters.
    #[arg(long, env = "HFS_NL_SEARCH_MAX_CHARS", default_value = "500")]
    pub nl_search_max_chars: usize,

    /// Prefix length, 0 to 128, by which the per-peer rate limits bill an
    /// unauthenticated IPv6 client (`$nl-search`, bulk-submit status polls).
    /// A client normally holds a whole /64 and could otherwise take a fresh
    /// budget from each of its addresses. Lower it for clients whose provider
    /// hands out a /56 or a /48. IPv4 clients are billed per address.
    #[arg(
        long,
        env = "HFS_RATE_LIMIT_IPV6_PREFIX",
        default_value = "64",
        value_parser = clap::value_parser!(u8).range(0..=128)
    )]
    pub rate_limit_ipv6_prefix: u8,

    /// Shorter prefix length, 0 to 128, by which the same limits bill an
    /// unauthenticated IPv6 client a second time, together with every other
    /// client in that network, at `rate_limit_ipv6_wide_factor` times the
    /// limit. A client that holds a /56 or a /48 is then slowed down when it
    /// moves between the /64s in it, without one busy /64 locking out the
    /// rest. Not applied unless it is shorter than `rate_limit_ipv6_prefix`.
    #[arg(
        long,
        env = "HFS_RATE_LIMIT_IPV6_WIDE_PREFIX",
        default_value = "48",
        value_parser = clap::value_parser!(u8).range(0..=128)
    )]
    pub rate_limit_ipv6_wide_prefix: u8,

    /// Multiple of the per-client limits, per window and per day, that all
    /// clients in one `rate_limit_ipv6_wide_prefix` network have together.
    /// `0` disables the wider limit.
    #[arg(long, env = "HFS_RATE_LIMIT_IPV6_WIDE_FACTOR", default_value = "16")]
    pub rate_limit_ipv6_wide_factor: u32,

    /// Reverse proxies in front of the server, as comma-separated CIDR
    /// blocks or single addresses (`10.0.0.0/8,192.0.2.7,fd00::/8`). Only a
    /// connection from one of them has its `X-Forwarded-For` read, and the
    /// per-address rate limits then count the right-most address in it that
    /// is not itself a trusted proxy. Empty, the default, never reads the
    /// header: behind a proxy every anonymous client then shares the
    /// proxy's bucket. The bound on failed-authentication log lines and
    /// AuditEvents counts, and names, the same address. Used for these
    /// only, never for authorization.
    #[arg(long, env = "HFS_TRUSTED_PROXIES", default_value = "")]
    pub trusted_proxies: TrustedProxies,
    /// Seed the spec conformance resources (SearchParameters and
    /// CompartmentDefinitions) into primary storage for every provisioned tenant
    /// — at startup and on tenant provisioning. Disable to leave storage
    /// untouched (e.g. in tests that assert exact resource counts).
    #[arg(long, env = "HFS_SEED_CONFORMANCE", default_value = "true")]
    pub seed_conformance: bool,

    /// Most large Bundle requests (bodies of 8 MiB or more) parsed and
    /// executed at once; further ones wait. 0 disables the gate. Unset, the
    /// gate defaults to 2 on SQLite-primary backends (where it stops
    /// write-lock timeouts under concurrent large imports) and stays off on
    /// every other backend, which handles that concurrency well and would
    /// only lose throughput to it. The gate is taken after the request body
    /// has been buffered, so it bounds parse-and-execute memory, not body
    /// buffering, and time spent waiting counts toward HFS_REQUEST_TIMEOUT.
    #[arg(long, env = "HFS_LARGE_BUNDLE_CONCURRENCY")]
    pub large_bundle_concurrency: Option<usize>,

    /// Export sink type: "fs" (default, local filesystem) or "s3" (AWS S3).
    #[arg(long, env = "HFS_EXPORT_SINK", default_value = "fs")]
    pub export_sink: String,

    /// Root directory for filesystem export sink.
    #[arg(long, env = "HFS_EXPORT_DIR", default_value = "./exports")]
    pub export_dir: String,

    /// S3 bucket name for S3 export sink.
    #[arg(long, env = "HFS_EXPORT_S3_BUCKET")]
    pub export_s3_bucket: Option<String>,

    /// S3 region for S3 export sink (defaults to AWS credential-chain region).
    #[arg(long, env = "HFS_EXPORT_S3_REGION")]
    pub export_s3_region: Option<String>,

    /// Custom S3 endpoint URL for the S3 export sink (e.g. MinIO).
    #[arg(long, env = "HFS_EXPORT_S3_ENDPOINT", hide_env_values = true)]
    pub export_s3_endpoint: Option<String>,

    /// Use path-style S3 addressing; forced on when an endpoint is set.
    #[arg(long, env = "HFS_EXPORT_S3_FORCE_PATH_STYLE", default_value = "false")]
    pub export_s3_force_path_style: bool,

    /// Pre-signed URL TTL (seconds) for S3 export sink.
    ///
    /// Defaults to 24 hours: the SQL-on-FHIR spec requires `output.location`
    /// download URLs to remain valid for at least 24 hours after export
    /// completion (matching the `Expires` header on the completion poll).
    ///
    /// Each URL handed out on a manifest poll is further capped at what is
    /// left of the job's `HFS_EXPORT_OUTPUT_TTL` retention (never below 60
    /// seconds), so it does not outlive the object the reaper deletes.
    #[arg(long, env = "HFS_EXPORT_PRESIGN_TTL_SECS", default_value = "86400")]
    pub export_presign_ttl_secs: u64,

    /// Maximum concurrent export jobs.
    #[arg(long, env = "HFS_EXPORT_MAX_CONCURRENCY", default_value = "4")]
    pub export_max_concurrency: usize,

    /// Most export jobs one tenant may have queued or running at once. A job
    /// counts from kick-off until its worker ends, so a job cancelled while
    /// queued counts until its turn comes. Beyond it, `$sql-export` answers
    /// `429` with `Retry-After`.
    #[arg(long, env = "HFS_EXPORT_MAX_JOBS_PER_TENANT", default_value = "8")]
    pub export_max_jobs_per_tenant: usize,

    /// Most export jobs that requests without an authenticated principal may
    /// have queued or running at once, counted across all tenants. Without
    /// authentication the tenant is whatever the caller names, so the
    /// per-tenant limit alone does not bound such a caller. Beyond it,
    /// `$sql-export` answers `429` with `Retry-After`.
    #[arg(long, env = "HFS_EXPORT_MAX_JOBS_ANONYMOUS", default_value = "32")]
    pub export_max_jobs_anonymous: usize,

    /// Most export jobs one tenant runs at once; its further jobs stay queued
    /// without taking an `HFS_EXPORT_MAX_CONCURRENCY` slot. Unset, it is one
    /// less than `HFS_EXPORT_MAX_CONCURRENCY` (at least 1), so one tenant
    /// cannot hold every slot.
    #[arg(long, env = "HFS_EXPORT_MAX_RUNNING_JOBS_PER_TENANT")]
    pub export_max_running_jobs_per_tenant: Option<usize>,

    /// Time limit, seconds, of the ViewDefinition subjects of one export job,
    /// counted from when the job starts running. A job past it fails with a
    /// `504` `timeout`. `0` disables the limit.
    #[arg(long, env = "HFS_EXPORT_VIEW_TIMEOUT_SECS", default_value = "3600")]
    pub export_view_timeout_secs: u64,

    /// Target rows per output shard for `$sql-export`.
    /// Large result sets are split into multiple files of this size.
    /// A ViewDefinition subject's rows are written as each shard fills, so it
    /// holds at most this many rows in memory.
    #[arg(long, env = "HFS_EXPORT_SHARD_ROWS", default_value = "500000")]
    pub export_shard_rows: usize,

    /// Export job controller backend: "memory" (default, in-process).
    /// Future values: "kafka", "sqs".
    #[arg(long, env = "HFS_EXPORT_CONTROLLER", default_value = "memory")]
    pub export_controller: String,

    /// Retention (seconds) for a finished export job's output and bookkeeping.
    ///
    /// Defaults to 24 hours, matching the `Expires` header on the completion
    /// poll. After this period the cleanup reaper deletes the output shards and
    /// drops the job, so subsequent polls/downloads return 404.
    #[arg(long, env = "HFS_EXPORT_OUTPUT_TTL", default_value = "86400")]
    pub export_output_ttl_secs: u64,

    /// How often (seconds) the cleanup reaper scans for expired export jobs.
    #[arg(long, env = "HFS_EXPORT_CLEANUP_INTERVAL", default_value = "300")]
    pub export_cleanup_interval_secs: u64,

    /// Maximum rows in a SQL Query's own result, for `$sql-run` and
    /// `$sql-export` alike (dependencies are bounded separately by
    /// `HFS_SOF_SQLQUERY_MAX_SOURCE_ROWS_PER_VD`).
    #[arg(long, env = "HFS_SOF_SQLQUERY_MAX_ROWS", default_value = "100000")]
    pub sof_sqlquery_max_rows: usize,

    /// Maximum rows materialized per depends-on dependency (a ViewDefinition
    /// or a nested SQL View) by `$sql-run` and `$sql-export`, on the backends
    /// that have no SQL engine (MongoDB, S3).
    ///
    /// There each dependency is materialized in full before the query's own
    /// `WHERE` runs, so a dependency that produces more rows than this fails
    /// the request with a `422` naming the dependency. Narrow it with a
    /// ViewDefinition `where`, or raise this limit. SQLite and PostgreSQL run
    /// the query inside the primary database and materialize nothing, so the
    /// limit is not used there.
    #[arg(
        long,
        env = "HFS_SOF_SQLQUERY_MAX_SOURCE_ROWS_PER_VD",
        default_value = "1000000"
    )]
    pub sof_sqlquery_max_source_rows_per_vd: usize,

    /// Maximum number of nodes in a `$sql-run`/`$sql-export` subject's
    /// resolved dependency graph — every ViewDefinition and SQLView Library
    /// the two-phase resolver reaches, not just the subject's direct
    /// `depends-on` entries (SQLView nesting can pull in a graph several
    /// levels deep; see `handlers::sof::graph`). A single Library may also
    /// declare at most 4 × this many `relatedArtifact` depends-on entries;
    /// more is a `400` before that Library's own dependencies are fetched.
    #[arg(long, env = "HFS_SOF_SQLQUERY_MAX_VDS", default_value = "16")]
    pub sof_sqlquery_max_vds: usize,

    /// Hard timeout (seconds) for a SQL Query in `$sql-run` and `$sql-export`
    /// alike: the one statement it is on SQLite and PostgreSQL (with
    /// `HFS_SOF_PG_DECORRELATE=true`, a fallback retry on an eligible, settled
    /// SQL or data error shares the remaining budget; timeouts, cancellations,
    /// and read-only violations are never retried, and an exhausted deadline
    /// prevents the retry from running), or each statement it runs (its own
    /// SQL and each SQL View's) on MongoDB and S3.
    #[arg(long, env = "HFS_SOF_SQLQUERY_TIMEOUT_SECS", default_value = "30")]
    pub sof_sqlquery_timeout_secs: u64,

    /// SQLite and PostgreSQL only, off by default: extend selective
    /// `search_index` clinical code prefiltering (`code` / `vaccineCode`) to
    /// multi-table joins, CTEs, subqueries, `IN (...)` lists, and ViewDefinition
    /// `where` `or` disjunctions, raising the candidate cap from 2,000 to
    /// 20,000. Unset or `false`, only the default single-table / view-`where`
    /// equality path (cap 2,000) runs.
    ///
    /// Known limits when enabled: row order without `ORDER BY` may differ;
    /// relies on `search_index` completeness (a store written without
    /// SearchParameter definitions or upgraded with pre-existing non-string
    /// codes must be reindexed first); a row the prefilter excludes is never
    /// evaluated, so an expression error that only that row would raise (such
    /// as division by zero) does not occur (on the default path, whether it
    /// occurs already depends on the plan).
    #[arg(long, env = "HFS_SOF_MULTITABLE_PREFILTER", default_value = "false")]
    pub sof_multitable_prefilter: bool,

    /// PostgreSQL only, off by default: decorrelate eligible correlated
    /// `EXISTS` and scalar aggregate subqueries in full-mode (non-peek,
    /// non-export, non-sliced) SQL Query `SELECT` projections into
    /// hash-joinable CTEs. Set to `true` to enable it; unset or `false`, every
    /// SQL Query runs as written. A rewrite can raise a data error the
    /// original would not; on an eligible, settled SQL or data error HFS rolls
    /// back a savepoint and re-runs the original statement once within the
    /// same read-only transaction and remaining timeout (timeouts,
    /// cancellations, and read-only violations are never retried, and an
    /// exhausted deadline prevents the retry from running), so results are
    /// unchanged but that query costs a retry. Without an explicit `ORDER BY`,
    /// decorrelated queries may return rows in a different order, so a
    /// different subset may appear when truncated by
    /// `HFS_SOF_SQLQUERY_MAX_ROWS`. Requires PostgreSQL's default
    /// `NAMEDATALEN = 64` (`max_identifier_length = 63`); servers compiled
    /// with a smaller `NAMEDATALEN` are unsupported.
    #[arg(
        long,
        env = "HFS_SOF_PG_DECORRELATE",
        default_value = "false",
        action = clap::ArgAction::Set,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    pub sof_pg_decorrelate: bool,

    /// PostgreSQL only, off by default: fuse statically `0..1` scalar prefixes
    /// of ViewDefinition `forEach` / `forEachOrNull` paths (such as
    /// `code.coding` on `Condition`) into a single type-guarded
    /// `LATERAL jsonb_array_elements(...)` unnest instead of one unnest per
    /// segment. Set to `true` to enable; unset or `false`, every
    /// ViewDefinition compiles to the default per-segment lateral unnests.
    #[arg(
        long,
        env = "HFS_SOF_PG_SCALAR_FOREACH_FUSION",
        default_value = "false",
        action = clap::ArgAction::Set,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    pub sof_pg_scalar_foreach_fusion: bool,

    /// Add an `X-HFS-Runner` response header naming the SQL-on-FHIR runner
    /// that served a `$sql-run` ViewDefinition request (e.g. `sqlite-indb`,
    /// `postgres-indb`, `in-process`).
    ///
    /// Off by default because it discloses the storage backend to every
    /// caller; it is meant for debugging.
    #[arg(long, env = "HFS_SOF_RUNNER_HEADER", default_value = "false")]
    pub sof_runner_header: bool,

    /// Master switch for `$sql-run` `Prefer: peek` bounded preview mode.
    /// When `false`, `Prefer: peek` is ignored everywhere (no `Preference-Applied`,
    /// no `/metadata` extension, and `$sql-export` ignores it as well).
    #[arg(long, env = "HFS_SOF_PEEK_ENABLED", default_value = "true")]
    pub sof_peek_enabled: bool,

    /// Default wall-clock budget (seconds) for `$sql-run` `Prefer: peek` when
    /// the caller omits `wait=N`. Must be at least 1 and no larger than
    /// `HFS_SOF_PEEK_MAX_WAIT_SECS`.
    #[arg(long, env = "HFS_SOF_PEEK_DEFAULT_WAIT_SECS", default_value = "5")]
    pub sof_peek_default_wait_secs: u64,

    /// Maximum wall-clock budget (seconds) accepted for `$sql-run`
    /// `Prefer: peek, wait=N`. Larger client `wait` values are clamped to
    /// `min(HFS_SOF_PEEK_MAX_WAIT_SECS, HFS_REQUEST_TIMEOUT - 1)`. Must be at
    /// least 1 and at most 3600 ([`SOF_PEEK_MAX_WAIT_SECS_LIMIT`]).
    #[arg(long, env = "HFS_SOF_PEEK_MAX_WAIT_SECS", default_value = "30")]
    pub sof_peek_max_wait_secs: u64,

    /// Maximum live resources read per relation during a `$sql-run` peek
    /// before stopping with `stop=scan`.
    #[arg(long, env = "HFS_SOF_PEEK_MAX_RESOURCES", default_value = "50000")]
    pub sof_peek_max_resources: usize,

    /// Maximum value accepted for the `patients=K` parameter of
    /// `Prefer: peek; patients=K`.
    #[arg(long, env = "HFS_SOF_PEEK_MAX_PATIENTS", default_value = "1000")]
    pub sof_peek_max_patients: usize,

    /// Internal test hook overriding the first page size of the adaptive
    /// `$sql-run` peek loop (default `None` => 256).
    #[arg(skip)]
    #[doc(hidden)]
    pub sof_peek_first_page_size: Option<usize>,

    /// URL of the Helios Terminology Server (HTS) for terminology operations.
    ///
    /// When set, HFS delegates the following operations to the HTS:
    /// - FHIR search `:in` modifier  → `POST /ValueSet/$expand`
    /// - FHIR search token `:below` / `:above` on `system|code` → `POST /ValueSet/$expand`
    ///   (`:not-in` is not implemented and is answered `501`)
    /// - FHIRPath `memberOf()` → `POST /ValueSet/$validate-code` (via env var passthrough)
    /// - FHIRPath `subsumes()` → `POST /CodeSystem/$subsumes` (via env var passthrough)
    /// - The terminology operations clients send to HFS (`CodeSystem/$lookup`,
    ///   `ValueSet/$expand`, `ConceptMap/$translate`, …) → the same operation
    ///
    /// Leave unset (default: none) to disable terminology integration.
    /// Example: `http://localhost:8090`
    #[arg(long, env = "HFS_TERMINOLOGY_SERVER", hide_env_values = true)]
    pub terminology_server: Option<String>,

    /// Multitenancy configuration (loaded from environment variables).
    #[arg(skip)]
    pub multitenancy: MultitenancyConfig,

    /// Bulk data export configuration (loaded from environment variables).
    #[arg(skip)]
    pub bulk_export: BulkExportConfig,

    /// Bulk data submit configuration (loaded from environment variables).
    #[arg(skip)]
    pub bulk_submit: BulkSubmitConfig,

    /// Resource validation configuration (loaded from environment variables).
    #[arg(skip)]
    pub validation: ValidationConfig,

    /// Referential integrity on write (loaded from `HFS_REFERENCE_POLICY`).
    #[arg(skip)]
    pub reference_policy: ReferencePolicyConfig,
}

/// Parses an `auto`-or-count setting (`HFS_REINDEX_STREAMS`,
/// `HFS_POSTGRES_REINDEX_WIDTH`): `auto` (any case) or `0` mean "let the
/// server choose" and parse as `0`; otherwise a positive integer.
fn parse_auto_or_count(value: &str) -> Result<u32, String> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("auto") {
        return Ok(0);
    }
    value
        .parse::<u32>()
        .map_err(|_| format!("expected `auto` or a non-negative integer, got {value:?}"))
}

/// Prints secrets as `[redacted]` and configured URLs without their
/// credentials, query or fragment (#2149). Destructures every field, so a new
/// field fails to compile until it is listed here.
impl fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            port,
            host,
            allowed_hosts,
            log_level,
            max_body_size,
            request_timeout,
            batch_max_concurrency,
            large_bundle_concurrency,
            enable_cors,
            cors_origins,
            cors_methods,
            cors_headers,
            default_tenant,
            base_url,
            public_url_from_request,
            database_url,
            enable_request_id,
            return_gone,
            enable_versioning,
            require_if_match,
            update_create,
            default_fhir_version,
            data_dir,
            search_param_cache_ttl,
            default_page_size,
            max_page_size,
            everything_max_unpaged,
            storage_backend,
            elasticsearch_nodes,
            elasticsearch_index_prefix,
            elasticsearch_username,
            elasticsearch_password,
            elasticsearch_refresh_interval,
            elasticsearch_write_refresh,
            elasticsearch_nested_objects_limit,
            elasticsearch_max_terms_count,
            elasticsearch_request_timeout_ms,
            elasticsearch_bulk_max_bytes,
            elasticsearch_bulk_concurrency,
            elasticsearch_contained_sweep_concurrency,
            elasticsearch_reindex_refresh,
            elasticsearch_reindex_prepare_threads,
            reindex_batch_size,
            reindex_batch_bytes,
            reindex_streams,
            postgres_reindex_width,
            reindex_prefetch,
            sof_enabled,
            ui_enabled,
            dashboard_reconcile_interval_secs,
            dashboard_refresh_secs,
            dashboard_idle_refresh_secs,
            nl_search_enabled,
            nl_search_api_key,
            nl_search_model,
            nl_search_base_url,
            nl_search_rate_limit,
            nl_search_rate_window_secs,
            nl_search_daily_limit,
            nl_search_global_daily_limit,
            nl_search_max_chars,
            rate_limit_ipv6_prefix,
            rate_limit_ipv6_wide_prefix,
            rate_limit_ipv6_wide_factor,
            trusted_proxies,
            seed_conformance,
            export_sink,
            export_dir,
            export_s3_bucket,
            export_s3_region,
            export_s3_endpoint,
            export_s3_force_path_style,
            export_presign_ttl_secs,
            export_max_concurrency,
            export_max_jobs_per_tenant,
            export_max_jobs_anonymous,
            export_max_running_jobs_per_tenant,
            export_view_timeout_secs,
            export_shard_rows,
            export_controller,
            export_output_ttl_secs,
            export_cleanup_interval_secs,
            sof_sqlquery_max_rows,
            sof_sqlquery_max_source_rows_per_vd,
            sof_sqlquery_max_vds,
            sof_sqlquery_timeout_secs,
            sof_multitable_prefilter,
            sof_pg_decorrelate,
            sof_pg_scalar_foreach_fusion,
            sof_runner_header,
            sof_peek_enabled,
            sof_peek_default_wait_secs,
            sof_peek_max_wait_secs,
            sof_peek_max_resources,
            sof_peek_max_patients,
            sof_peek_first_page_size,
            terminology_server,
            multitenancy,
            bulk_export,
            bulk_submit,
            validation,
            reference_policy,
        } = self;
        f.debug_struct("ServerConfig")
            .field("port", port)
            .field("host", host)
            .field("allowed_hosts", allowed_hosts)
            .field("log_level", log_level)
            .field("max_body_size", max_body_size)
            .field("request_timeout", request_timeout)
            .field("batch_max_concurrency", batch_max_concurrency)
            .field("large_bundle_concurrency", large_bundle_concurrency)
            .field("enable_cors", enable_cors)
            .field("cors_origins", cors_origins)
            .field("cors_methods", cors_methods)
            .field("cors_headers", cors_headers)
            .field("default_tenant", default_tenant)
            .field("base_url", base_url)
            .field("public_url_from_request", public_url_from_request)
            .field(
                "database_url",
                &database_url
                    .as_deref()
                    .map(|url| debug_database_url(url, storage_backend)),
            )
            .field("enable_request_id", enable_request_id)
            .field("return_gone", return_gone)
            .field("enable_versioning", enable_versioning)
            .field("require_if_match", require_if_match)
            .field("update_create", update_create)
            .field("default_fhir_version", default_fhir_version)
            .field("data_dir", data_dir)
            .field("search_param_cache_ttl", search_param_cache_ttl)
            .field("default_page_size", default_page_size)
            .field("max_page_size", max_page_size)
            .field("everything_max_unpaged", everything_max_unpaged)
            .field("storage_backend", storage_backend)
            .field("elasticsearch_nodes", &redact_url_list(elasticsearch_nodes))
            .field("elasticsearch_index_prefix", elasticsearch_index_prefix)
            .field("elasticsearch_username", elasticsearch_username)
            .field(
                "elasticsearch_password",
                &elasticsearch_password.as_ref().map(|_| "[redacted]"),
            )
            .field(
                "elasticsearch_refresh_interval",
                elasticsearch_refresh_interval,
            )
            .field("elasticsearch_write_refresh", elasticsearch_write_refresh)
            .field(
                "elasticsearch_nested_objects_limit",
                elasticsearch_nested_objects_limit,
            )
            .field(
                "elasticsearch_max_terms_count",
                elasticsearch_max_terms_count,
            )
            .field(
                "elasticsearch_request_timeout_ms",
                elasticsearch_request_timeout_ms,
            )
            .field("elasticsearch_bulk_max_bytes", elasticsearch_bulk_max_bytes)
            .field(
                "elasticsearch_bulk_concurrency",
                elasticsearch_bulk_concurrency,
            )
            .field(
                "elasticsearch_contained_sweep_concurrency",
                elasticsearch_contained_sweep_concurrency,
            )
            .field(
                "elasticsearch_reindex_refresh",
                elasticsearch_reindex_refresh,
            )
            .field(
                "elasticsearch_reindex_prepare_threads",
                elasticsearch_reindex_prepare_threads,
            )
            .field("reindex_batch_size", reindex_batch_size)
            .field("reindex_batch_bytes", reindex_batch_bytes)
            .field("reindex_streams", reindex_streams)
            .field("postgres_reindex_width", postgres_reindex_width)
            .field("reindex_prefetch", reindex_prefetch)
            .field("sof_enabled", sof_enabled)
            .field("ui_enabled", ui_enabled)
            .field(
                "dashboard_reconcile_interval_secs",
                dashboard_reconcile_interval_secs,
            )
            .field("dashboard_refresh_secs", dashboard_refresh_secs)
            .field("dashboard_idle_refresh_secs", dashboard_idle_refresh_secs)
            .field("nl_search_enabled", nl_search_enabled)
            .field(
                "nl_search_api_key",
                &nl_search_api_key.as_ref().map(|_| "[redacted]"),
            )
            .field("nl_search_model", nl_search_model)
            .field("nl_search_base_url", &redact_url(nl_search_base_url))
            .field("nl_search_rate_limit", nl_search_rate_limit)
            .field("nl_search_rate_window_secs", nl_search_rate_window_secs)
            .field("nl_search_daily_limit", nl_search_daily_limit)
            .field("nl_search_global_daily_limit", nl_search_global_daily_limit)
            .field("nl_search_max_chars", nl_search_max_chars)
            .field("rate_limit_ipv6_prefix", rate_limit_ipv6_prefix)
            .field("rate_limit_ipv6_wide_prefix", rate_limit_ipv6_wide_prefix)
            .field("rate_limit_ipv6_wide_factor", rate_limit_ipv6_wide_factor)
            .field("trusted_proxies", trusted_proxies)
            .field("seed_conformance", seed_conformance)
            .field("export_sink", export_sink)
            .field("export_dir", export_dir)
            .field("export_s3_bucket", export_s3_bucket)
            .field("export_s3_region", export_s3_region)
            .field(
                "export_s3_endpoint",
                &export_s3_endpoint.as_deref().map(redact_url),
            )
            .field("export_s3_force_path_style", export_s3_force_path_style)
            .field("export_presign_ttl_secs", export_presign_ttl_secs)
            .field("export_max_concurrency", export_max_concurrency)
            .field("export_max_jobs_per_tenant", export_max_jobs_per_tenant)
            .field("export_max_jobs_anonymous", export_max_jobs_anonymous)
            .field(
                "export_max_running_jobs_per_tenant",
                export_max_running_jobs_per_tenant,
            )
            .field("export_view_timeout_secs", export_view_timeout_secs)
            .field("export_shard_rows", export_shard_rows)
            .field("export_controller", export_controller)
            .field("export_output_ttl_secs", export_output_ttl_secs)
            .field("export_cleanup_interval_secs", export_cleanup_interval_secs)
            .field("sof_sqlquery_max_rows", sof_sqlquery_max_rows)
            .field(
                "sof_sqlquery_max_source_rows_per_vd",
                sof_sqlquery_max_source_rows_per_vd,
            )
            .field("sof_sqlquery_max_vds", sof_sqlquery_max_vds)
            .field("sof_sqlquery_timeout_secs", sof_sqlquery_timeout_secs)
            .field("sof_multitable_prefilter", sof_multitable_prefilter)
            .field("sof_pg_decorrelate", sof_pg_decorrelate)
            .field("sof_pg_scalar_foreach_fusion", sof_pg_scalar_foreach_fusion)
            .field("sof_runner_header", sof_runner_header)
            .field("sof_peek_enabled", sof_peek_enabled)
            .field("sof_peek_default_wait_secs", sof_peek_default_wait_secs)
            .field("sof_peek_max_wait_secs", sof_peek_max_wait_secs)
            .field("sof_peek_max_resources", sof_peek_max_resources)
            .field("sof_peek_max_patients", sof_peek_max_patients)
            .field("sof_peek_first_page_size", sof_peek_first_page_size)
            .field(
                "terminology_server",
                &terminology_server.as_deref().map(redact_url),
            )
            .field("multitenancy", multitenancy)
            .field("bulk_export", bulk_export)
            .field("bulk_submit", bulk_submit)
            .field("validation", validation)
            .field("reference_policy", reference_policy)
            .finish()
    }
}

/// `url` for `Debug` output: the location the primary backend of
/// `storage_backend` would read from it, credentials and options removed.
fn debug_database_url(url: &str, storage_backend: &str) -> String {
    let backend = match storage_backend
        .parse::<StorageBackendMode>()
        .map(StorageBackendMode::primary_backend_kind)
    {
        Ok(BackendKind::Sqlite) => "sqlite",
        Ok(BackendKind::Postgres) => "postgres",
        Ok(BackendKind::MongoDB) => "mongodb",
        _ => "",
    };
    redact_database_url(url, backend)
}

/// A comma-separated URL list, each entry passed through [`redact_url`].
fn redact_url_list(urls: &str) -> String {
    urls.split(',')
        .map(|url| redact_url(url.trim()))
        .collect::<Vec<_>>()
        .join(",")
}

fn parse_public_base_url_arg(value: &str) -> Result<String, String> {
    crate::public_url::PublicUrl::parse(value).map(|url| url.as_str().to_string())
}

impl ServerConfig {
    /// Loads configuration for the HFS binary and reports command-line,
    /// environment, and validation errors to the caller.
    pub fn try_from_env() -> Result<Self, clap::Error> {
        Self::try_from_env_with_provenance().map(|(config, _)| config)
    }

    /// Like [`ServerConfig::try_from_env`], and also reports whether
    /// `default_fhir_version` came from its built-in default (`true`) rather
    /// than from `--default-fhir-version` or `HFS_DEFAULT_FHIR_VERSION`.
    ///
    /// Pass the flag to [`ServerConfig::implicit_default_fhir_version_error`].
    pub fn try_from_env_with_provenance() -> Result<(Self, bool), clap::Error> {
        Self::try_parse_from_with_provenance(std::env::args_os())
    }

    /// [`ServerConfig::try_from_env_with_provenance`] over an explicit
    /// argument list, whose first item is the program name.
    pub fn try_parse_from_with_provenance<I, T>(args: I) -> Result<(Self, bool), clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        let mut matches = Self::command().try_get_matches_from(args)?;
        let version_is_implicit = matches.value_source("default_fhir_version")
            == Some(clap::parser::ValueSource::DefaultValue);
        let parsed = Self::from_arg_matches_mut(&mut matches)
            .map_err(|error| error.format(&mut Self::command()))?;
        Ok((Self::finish_parsed(parsed)?, version_is_implicit))
    }

    fn finish_parsed(config: Self) -> Result<Self, clap::Error> {
        Self::finish_parsed_with(config, EnvSettings::default())
    }

    /// Reads the settings that are not command-line arguments from `env` and
    /// validates the whole configuration. A setting `env` could not read is
    /// an error, reported with the validation errors.
    fn finish_parsed_with(mut config: Self, mut env: EnvSettings) -> Result<Self, clap::Error> {
        config.multitenancy = MultitenancyConfig::read_env(&mut env);
        config.bulk_export = BulkExportConfig::read_env(&mut env);
        config.bulk_submit = BulkSubmitConfig::read_env(&mut env, BulkSubmitConfig::default());
        config.validation = ValidationConfig::read_env(&mut env);
        config.reference_policy = ReferencePolicyConfig::read_env(&mut env);
        config.normalize_public_base_url().map_err(|message| {
            clap::Error::raw(clap::error::ErrorKind::ValueValidation, message)
        })?;
        let mut errors = env.into_errors();
        if let Err(mut invalid) = config.validate() {
            errors.append(&mut invalid);
        }
        if !errors.is_empty() {
            return Err(clap::Error::raw(
                clap::error::ErrorKind::ValueValidation,
                errors.join("\n"),
            ));
        }
        Ok(config)
    }

    /// Parses the storage backend mode from the string field.
    pub fn storage_backend_mode(&self) -> Result<StorageBackendMode, String> {
        self.storage_backend.parse()
    }

    /// The large-Bundle admission gate size actually in effect: the
    /// operator's explicit `HFS_LARGE_BUNDLE_CONCURRENCY` if set, otherwise 2
    /// on SQLite-primary backends and 0 (off) elsewhere (#2020).
    ///
    /// The backend is read from `storage_backend`, not from the storage value
    /// handed to the app, and `storage_backend` defaults to `sqlite`. Code
    /// that embeds this crate with another backend must set `storage_backend`
    /// to match, or set `large_bundle_concurrency` explicitly; otherwise it
    /// gets the SQLite default of 2.
    pub fn effective_large_bundle_concurrency(&self) -> usize {
        self.large_bundle_concurrency.unwrap_or_else(|| {
            match self
                .storage_backend_mode()
                .map(StorageBackendMode::primary_backend_kind)
            {
                Ok(BackendKind::Sqlite) => 2,
                _ => 0,
            }
        })
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            port: 8080,
            host: "127.0.0.1".to_string(),
            allowed_hosts: String::new(),
            log_level: "info".to_string(),
            max_body_size: 128 * 1024 * 1024, // 128 MiB (#1662)
            request_timeout: 30,
            batch_max_concurrency: 16,
            enable_cors: true,
            cors_origins: "*".to_string(),
            cors_methods: "GET,POST,PUT,PATCH,DELETE,OPTIONS".to_string(),
            cors_headers: "Content-Type,Authorization,Accept,If-Match,If-None-Match,If-None-Exist,If-Modified-Since,Prefer,X-Tenant-ID,Content-Encoding".to_string(),
            default_tenant: "default".to_string(),
            base_url: "http://localhost:8080".to_string(),
            public_url_from_request: false,
            database_url: None,
            enable_request_id: true,
            return_gone: true,
            enable_versioning: true,
            require_if_match: false,
            update_create: UpdateCreatePolicy::All,
            default_fhir_version: FhirVersion::default_enabled(),
            data_dir: None,
            search_param_cache_ttl: 3600,
            default_page_size: 20,
            max_page_size: 1000,
            everything_max_unpaged: 10000,
            storage_backend: "sqlite".to_string(),
            elasticsearch_nodes: "http://localhost:9200".to_string(),
            elasticsearch_index_prefix: "hfs".to_string(),
            elasticsearch_username: None,
            elasticsearch_password: None,
            elasticsearch_refresh_interval: "1s".to_string(),
            elasticsearch_write_refresh: "false".to_string(),
            elasticsearch_nested_objects_limit: 50_000,
            elasticsearch_max_terms_count: 65_536,
            elasticsearch_request_timeout_ms: 30_000,
            elasticsearch_bulk_max_bytes: 10 * 1024 * 1024,
            elasticsearch_bulk_concurrency: 4,
            elasticsearch_contained_sweep_concurrency: 0,
            elasticsearch_reindex_prepare_threads: 0,
            elasticsearch_reindex_refresh: None,
            reindex_batch_size: 1000,
            reindex_batch_bytes: 32 * 1024 * 1024,
            reindex_streams: 0,
            postgres_reindex_width: 0,
            reindex_prefetch: true,
            sof_enabled: true,
            ui_enabled: true,
            dashboard_reconcile_interval_secs: 30,
            dashboard_refresh_secs: 5,
            dashboard_idle_refresh_secs: 10,
            nl_search_enabled: true,
            nl_search_api_key: None,
            nl_search_model: "claude-opus-4-8".to_string(),
            nl_search_base_url: "https://api.anthropic.com".to_string(),
            nl_search_rate_limit: 10,
            nl_search_rate_window_secs: 60,
            nl_search_daily_limit: 200,
            nl_search_global_daily_limit: 10_000,
            nl_search_max_chars: 500,
            rate_limit_ipv6_prefix: 64,
            rate_limit_ipv6_wide_prefix: 48,
            rate_limit_ipv6_wide_factor: 16,
            trusted_proxies: TrustedProxies::default(),
            seed_conformance: true,
            large_bundle_concurrency: None,
            export_sink: "fs".to_string(),
            export_dir: "./exports".to_string(),
            export_s3_bucket: None,
            export_s3_region: None,
            export_s3_endpoint: None,
            export_s3_force_path_style: false,
            export_presign_ttl_secs: 86_400,
            export_max_concurrency: 4,
            export_max_jobs_per_tenant: 8,
            export_max_jobs_anonymous: 32,
            export_max_running_jobs_per_tenant: None,
            export_view_timeout_secs: 3600,
            export_shard_rows: 500_000,
            export_controller: "memory".to_string(),
            export_output_ttl_secs: 86_400,
            export_cleanup_interval_secs: 300,
            sof_sqlquery_max_rows: 100_000,
            sof_sqlquery_max_source_rows_per_vd: 1_000_000,
            sof_sqlquery_max_vds: 16,
            sof_sqlquery_timeout_secs: 30,
            sof_multitable_prefilter: false,
            sof_pg_decorrelate: false,
            sof_pg_scalar_foreach_fusion: false,
            sof_runner_header: false,
            sof_peek_enabled: true,
            sof_peek_default_wait_secs: 5,
            sof_peek_max_wait_secs: 30,
            sof_peek_max_resources: 50_000,
            sof_peek_max_patients: 1_000,
            sof_peek_first_page_size: None,
            terminology_server: None,
            multitenancy: MultitenancyConfig::default(),
            bulk_export: BulkExportConfig::default(),
            bulk_submit: BulkSubmitConfig::default(),
            validation: ValidationConfig::default(),
            reference_policy: ReferencePolicyConfig::default(),
        }
    }
}

impl ServerConfig {
    /// The most export jobs one tenant runs at once:
    /// `HFS_EXPORT_MAX_RUNNING_JOBS_PER_TENANT`, or one less than
    /// `HFS_EXPORT_MAX_CONCURRENCY` when it is unset. Never below 1.
    pub fn effective_export_max_running_jobs_per_tenant(&self) -> usize {
        self.export_max_running_jobs_per_tenant
            .unwrap_or_else(|| self.export_max_concurrency.saturating_sub(1))
            .max(1)
    }

    /// The time limit of an export job's ViewDefinition subjects
    /// (`HFS_EXPORT_VIEW_TIMEOUT_SECS`), or `None` when it is `0`.
    pub fn export_view_timeout(&self) -> Option<std::time::Duration> {
        (self.export_view_timeout_secs > 0)
            .then(|| std::time::Duration::from_secs(self.export_view_timeout_secs))
    }

    /// Creates a new ServerConfig from environment variables.
    ///
    /// This is a convenience method that parses environment variables without
    /// requiring command line arguments.
    pub fn from_env() -> Self {
        // Try to parse from environment, falling back to defaults
        let mut config = Self::try_parse().unwrap_or_default();
        // Load multitenancy config from environment
        config.multitenancy = MultitenancyConfig::from_env();
        // Load bulk export config from environment
        config.bulk_export = BulkExportConfig::from_env();
        // Load bulk submit config from environment, over the defaults the
        // storage mode selects (index during ingest on ES composites).
        config.bulk_submit = BulkSubmitConfig::from_env_with_defaults(
            BulkSubmitConfig::defaults_for(config.storage_backend_mode().ok()),
        );
        // Load validation config from environment
        config.validation = ValidationConfig::from_env();
        config.reference_policy = ReferencePolicyConfig::from_env();
        config
    }

    /// Validates and removes trailing slashes from the configured public base.
    pub fn normalize_public_base_url(&mut self) -> Result<(), String> {
        self.base_url = crate::public_url::PublicUrl::parse(&self.base_url)?
            .as_str()
            .to_string();
        Ok(())
    }

    /// Returns a startup error when `default_fhir_version` was not chosen by
    /// the operator and this build has no R4 to default to.
    ///
    /// `version_is_implicit` is the flag from
    /// [`ServerConfig::try_from_env_with_provenance`]. Without the `R4` feature
    /// the built-in default is the first enabled version. Every R5 or R6 build
    /// also enables R4B (helios-audit turns it on), so that first version would
    /// be R4B, and a server left on it would parse, store and advertise R4B
    /// (4.3.0) for requests that name no version. That is hard to undo once
    /// data is written (#2064), so the operator has to choose. A build with a
    /// single enabled version (for example R4B only) has nothing to choose
    /// between, and a build with R4 defaults to R4; neither returns an error.
    pub fn implicit_default_fhir_version_error(&self, version_is_implicit: bool) -> Option<String> {
        let enabled: Vec<&str> = FhirVersion::enabled_versions()
            .iter()
            .map(|version| version.as_str())
            .collect();
        implicit_default_fhir_version_error_for(&enabled, version_is_implicit)
    }

    /// Returns why a loopback public base is unsafe for the configured listener.
    ///
    /// A loopback URL is safe only when the listener is also loopback and the
    /// effective advertised port matches the listener port.
    pub fn loopback_public_base_warning(&self) -> Option<String> {
        let public_url = crate::public_url::PublicUrl::parse(&self.base_url).ok()?;
        if !public_url.is_loopback() {
            return None;
        }

        let listener_host = self
            .host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(&self.host);
        let listener_is_loopback = match listener_host.parse::<std::net::IpAddr>() {
            Ok(address) => address.is_loopback(),
            Err(_) => listener_host.eq_ignore_ascii_case("localhost"),
        };
        let port_matches = public_url.port_or_known_default() == Some(self.port);

        match (listener_is_loopback, port_matches) {
            (true, true) => None,
            (false, true) => Some(format!(
                "HFS_BASE_URL '{}' advertises a loopback host while HFS listens on {}",
                public_url.as_str(),
                self.socket_addr()
            )),
            (true, false) => Some(format!(
                "HFS_BASE_URL '{}' advertises a different port from listener {}",
                public_url.as_str(),
                self.socket_addr()
            )),
            (false, false) => Some(format!(
                "HFS_BASE_URL '{}' advertises a loopback host and a different port from listener {}",
                public_url.as_str(),
                self.socket_addr()
            )),
        }
    }

    /// Returns the socket address to bind to.
    pub fn socket_addr(&self) -> String {
        match self.host.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V6(address)) => format!("[{address}]:{}", self.port),
            _ => format!("{}:{}", self.host, self.port),
        }
    }

    /// Returns the full base URL for the server.
    pub fn full_base_url(&self) -> &str {
        &self.base_url
    }

    /// Validates the configuration and returns errors if any.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();

        if let Some(error) = dead_tenant_claim_variable(std::env::var_os("HFS_JWT_TENANT_CLAIM")) {
            errors.push(error);
        }

        if self.port == 0 {
            errors.push("Port cannot be 0".to_string());
        }

        if self.max_body_size == 0 {
            errors.push("Max body size cannot be 0".to_string());
        }

        if self.request_timeout == 0 {
            errors.push("Request timeout cannot be 0".to_string());
        }

        if self.batch_max_concurrency == 0 {
            errors.push("Batch max concurrency cannot be 0".to_string());
        }

        if self.export_max_jobs_per_tenant == 0 {
            errors.push("HFS_EXPORT_MAX_JOBS_PER_TENANT cannot be 0".to_string());
        }

        if self.export_max_jobs_anonymous == 0 {
            errors.push("HFS_EXPORT_MAX_JOBS_ANONYMOUS cannot be 0".to_string());
        }

        if self.export_max_running_jobs_per_tenant == Some(0) {
            errors.push("HFS_EXPORT_MAX_RUNNING_JOBS_PER_TENANT cannot be 0".to_string());
        }

        if self.sof_peek_default_wait_secs == 0 {
            errors.push("HFS_SOF_PEEK_DEFAULT_WAIT_SECS cannot be 0".to_string());
        }
        if self.sof_peek_max_wait_secs == 0 {
            errors.push("HFS_SOF_PEEK_MAX_WAIT_SECS cannot be 0".to_string());
        }
        if self.sof_peek_max_wait_secs > SOF_PEEK_MAX_WAIT_SECS_LIMIT {
            errors.push(format!(
                "HFS_SOF_PEEK_MAX_WAIT_SECS ({}) cannot exceed {SOF_PEEK_MAX_WAIT_SECS_LIMIT}",
                self.sof_peek_max_wait_secs
            ));
        }
        if self.sof_peek_default_wait_secs > self.sof_peek_max_wait_secs {
            errors.push(format!(
                "HFS_SOF_PEEK_DEFAULT_WAIT_SECS ({}) cannot exceed HFS_SOF_PEEK_MAX_WAIT_SECS ({})",
                self.sof_peek_default_wait_secs, self.sof_peek_max_wait_secs
            ));
        }
        if self.sof_peek_max_resources == 0 {
            errors.push("HFS_SOF_PEEK_MAX_RESOURCES cannot be 0".to_string());
        }
        if self.sof_peek_max_patients == 0 {
            errors.push("HFS_SOF_PEEK_MAX_PATIENTS cannot be 0".to_string());
        }

        if self.elasticsearch_nested_objects_limit == 0 {
            errors.push("Elasticsearch nested objects limit cannot be 0".to_string());
        }

        if self.elasticsearch_max_terms_count == 0 {
            errors.push("Elasticsearch max terms count cannot be 0".to_string());
        }

        if self.elasticsearch_request_timeout_ms == 0 {
            errors.push("Elasticsearch request timeout cannot be 0".to_string());
        }

        if self.elasticsearch_bulk_max_bytes == 0 {
            errors.push("Elasticsearch bulk max bytes cannot be 0".to_string());
        }

        if self.elasticsearch_bulk_concurrency == 0 {
            errors.push("Elasticsearch bulk concurrency cannot be 0".to_string());
        }
        if self.reindex_batch_size == 0 {
            errors.push("Reindex batch size cannot be 0".to_string());
        }

        if self.dashboard_reconcile_interval_secs == 0 {
            errors.push("Dashboard reconcile interval cannot be 0".to_string());
        }

        if self.dashboard_refresh_secs == 0 {
            errors.push("Dashboard refresh interval cannot be 0".to_string());
        }

        if self.dashboard_idle_refresh_secs == 0 {
            errors.push("Dashboard idle refresh interval cannot be 0".to_string());
        } else if self.dashboard_idle_refresh_secs < self.dashboard_refresh_secs {
            errors.push(format!(
                "Dashboard idle refresh interval ({}) must be greater than or equal to the dashboard refresh interval ({})",
                self.dashboard_idle_refresh_secs, self.dashboard_refresh_secs
            ));
        }

        if self.default_page_size == 0 {
            errors.push("Default page size cannot be 0".to_string());
        }

        if self.default_page_size > self.max_page_size {
            errors.push("Default page size cannot exceed max page size".to_string());
        }

        if let Err(error) = crate::public_url::PublicUrl::parse(&self.base_url) {
            errors.push(error);
        }

        // A reserved default tenant is the isolation hole of issue #317 in
        // configuration shape: `main.rs` auto-provisions the configured default
        // at boot, which would materialise the sentinel in the registry, and
        // every request that names no tenant would land in the shared tenant.
        // Fail at startup rather than per request — a per-request rejection
        // would be an outage with a confusing cause, and there is no sane
        // fallback when the fallback itself is the invalid value.
        if helios_persistence::tenant::TenantId::is_reserved(&self.default_tenant) {
            errors.push(format!(
                "HFS_DEFAULT_TENANT '{}' is reserved for internal use and cannot be \
                 the default tenant",
                self.default_tenant
            ));
        }

        // The export sink is only wired when SQL-on-FHIR is, so a leftover
        // `HFS_EXPORT_*` setting on a server with SoF off is not an error.
        if self.sof_enabled {
            match self.export_sink.trim().to_lowercase().as_str() {
                "fs" => {}
                "s3" => {
                    if !cfg!(feature = "s3") {
                        errors.push(
                            "HFS_EXPORT_SINK=s3 requires the 's3' feature. \
                             Build with: cargo build -p helios-hfs --features s3"
                                .to_string(),
                        );
                    }
                    if self
                        .export_s3_bucket
                        .as_deref()
                        .map(str::trim)
                        .filter(|b| !b.is_empty())
                        .is_none()
                    {
                        errors.push(
                            "HFS_EXPORT_S3_BUCKET is required when HFS_EXPORT_SINK=s3".to_string(),
                        );
                    }
                    if let Some(endpoint) = self
                        .export_s3_endpoint
                        .as_deref()
                        .map(str::trim)
                        .filter(|e| !e.is_empty())
                    {
                        let valid = url::Url::parse(endpoint).is_ok_and(|u| {
                            matches!(u.scheme(), "http" | "https") && u.host_str().is_some()
                        });
                        if !valid {
                            errors.push(format!(
                                "HFS_EXPORT_S3_ENDPOINT must be an http(s) URL with a host, \
                                 e.g. http://localhost:9000; got '{endpoint}'"
                            ));
                        }
                    }
                }
                other => {
                    errors.push(format!(
                        "HFS_EXPORT_SINK must be 'fs' or 's3', got '{other}'"
                    ));
                }
            }
        }

        if let Err(mut bulk_errors) = self.bulk_export.validate() {
            errors.append(&mut bulk_errors);
        }

        if let Err(mut submit_errors) = self.bulk_submit.validate() {
            errors.append(&mut submit_errors);
        }

        if let Err(mut validation_errors) = self.validation.validate() {
            errors.append(&mut validation_errors);
        }

        // Remote terminology checking needs a terminology server to call.
        if self.validation.terminology == "remote" && self.terminology_server.is_none() {
            errors.push(
                "HFS_VALIDATION_TERMINOLOGY=remote requires HFS_TERMINOLOGY_SERVER".to_string(),
            );
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Creates a configuration suitable for testing.
    ///
    /// This uses ephemeral port 0 and disables features that might interfere
    /// with tests.
    pub fn for_testing() -> Self {
        Self {
            port: 0, // Let OS assign port
            host: "127.0.0.1".to_string(),
            allowed_hosts: String::new(),
            log_level: "debug".to_string(),
            max_body_size: 128 * 1024 * 1024,
            request_timeout: 5, // Shorter timeout for tests
            batch_max_concurrency: 16,
            enable_cors: false,
            cors_origins: "*".to_string(),
            cors_methods: "*".to_string(),
            cors_headers: "*".to_string(),
            default_tenant: "test-tenant".to_string(),
            base_url: "http://localhost:0".to_string(),
            public_url_from_request: false,
            database_url: None,
            enable_request_id: false,
            return_gone: true,
            enable_versioning: true,
            require_if_match: false,
            update_create: UpdateCreatePolicy::All,
            default_fhir_version: FhirVersion::default_enabled(),
            data_dir: None,
            search_param_cache_ttl: 3600,
            default_page_size: 10,
            max_page_size: 100,
            everything_max_unpaged: 10000,
            storage_backend: "sqlite".to_string(),
            elasticsearch_nodes: "http://localhost:9200".to_string(),
            elasticsearch_index_prefix: "hfs".to_string(),
            elasticsearch_username: None,
            elasticsearch_password: None,
            elasticsearch_refresh_interval: "1s".to_string(),
            elasticsearch_write_refresh: "false".to_string(),
            elasticsearch_nested_objects_limit: 50_000,
            elasticsearch_max_terms_count: 65_536,
            elasticsearch_request_timeout_ms: 30_000,
            elasticsearch_bulk_max_bytes: 10 * 1024 * 1024,
            elasticsearch_bulk_concurrency: 4,
            elasticsearch_contained_sweep_concurrency: 0,
            elasticsearch_reindex_prepare_threads: 0,
            elasticsearch_reindex_refresh: None,
            reindex_batch_size: 1000,
            reindex_batch_bytes: 32 * 1024 * 1024,
            reindex_streams: 0,
            postgres_reindex_width: 0,
            reindex_prefetch: true,
            sof_enabled: true,
            ui_enabled: true,
            dashboard_reconcile_interval_secs: 30,
            dashboard_refresh_secs: 5,
            dashboard_idle_refresh_secs: 10,
            nl_search_enabled: true,
            nl_search_api_key: None,
            nl_search_model: "claude-opus-4-8".to_string(),
            nl_search_base_url: "https://api.anthropic.com".to_string(),
            nl_search_rate_limit: 10,
            nl_search_rate_window_secs: 60,
            nl_search_daily_limit: 200,
            nl_search_global_daily_limit: 10_000,
            nl_search_max_chars: 500,
            rate_limit_ipv6_prefix: 64,
            rate_limit_ipv6_wide_prefix: 48,
            rate_limit_ipv6_wide_factor: 16,
            trusted_proxies: TrustedProxies::default(),
            seed_conformance: true,
            large_bundle_concurrency: None,
            export_sink: "fs".to_string(),
            export_dir: "./exports".to_string(),
            export_s3_bucket: None,
            export_s3_region: None,
            export_s3_endpoint: None,
            export_s3_force_path_style: false,
            export_presign_ttl_secs: 86_400,
            export_max_concurrency: 4,
            export_max_jobs_per_tenant: 8,
            export_max_jobs_anonymous: 32,
            export_max_running_jobs_per_tenant: None,
            export_view_timeout_secs: 3600,
            export_shard_rows: 500_000,
            export_controller: "memory".to_string(),
            export_output_ttl_secs: 86_400,
            export_cleanup_interval_secs: 300,
            sof_sqlquery_max_rows: 100_000,
            sof_sqlquery_max_source_rows_per_vd: 1_000_000,
            sof_sqlquery_max_vds: 16,
            sof_sqlquery_timeout_secs: 30,
            sof_multitable_prefilter: false,
            sof_pg_decorrelate: false,
            sof_pg_scalar_foreach_fusion: false,
            sof_runner_header: false,
            sof_peek_enabled: true,
            sof_peek_default_wait_secs: 5,
            sof_peek_max_wait_secs: 30,
            sof_peek_max_resources: 50_000,
            sof_peek_max_patients: 1_000,
            sof_peek_first_page_size: None,
            terminology_server: None,
            multitenancy: MultitenancyConfig::default(),
            bulk_export: BulkExportConfig::default(),
            bulk_submit: BulkSubmitConfig::default(),
            validation: ValidationConfig::default(),
            reference_policy: ReferencePolicyConfig::default(),
        }
    }

    /// Returns the multitenancy configuration.
    pub fn multitenancy(&self) -> &MultitenancyConfig {
        &self.multitenancy
    }
}

/// Decides whether an implicit default FHIR version is a startup error, given
/// the names of the versions this build enables.
///
/// Takes plain names rather than reading [`FhirVersion::enabled_versions`] so
/// the decision and its message can be unit-tested in any build, including the
/// default R4 build where the error never fires.
fn implicit_default_fhir_version_error_for(
    enabled: &[&str],
    version_is_implicit: bool,
) -> Option<String> {
    let has_r4 = enabled.contains(&"R4");
    if !version_is_implicit || has_r4 || enabled.len() < 2 {
        return None;
    }

    let enabled_list = enabled.join(", ");
    Some(format!(
        "HFS_DEFAULT_FHIR_VERSION is not set and this build does not include R4, so there is \
         no default FHIR version to fall back to. This build enables: {enabled_list}. R4B is \
         always enabled alongside R5 and R6 because helios-audit requires it. Set \
         HFS_DEFAULT_FHIR_VERSION (or --default-fhir-version) to one of the enabled versions"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #2020 review: unset, the large-Bundle gate is on (2) only when the
    /// primary backend is SQLite; an explicit value wins everywhere.
    #[test]
    fn large_bundle_gate_defaults_by_backend() {
        let mut config = ServerConfig::default();
        assert_eq!(config.effective_large_bundle_concurrency(), 2);

        config.storage_backend = "sqlite-elasticsearch".to_string();
        assert_eq!(config.effective_large_bundle_concurrency(), 2);

        for backend in ["postgres", "postgres-elasticsearch", "mongodb", "s3"] {
            config.storage_backend = backend.to_string();
            assert_eq!(config.effective_large_bundle_concurrency(), 0, "{backend}");
        }

        config.large_bundle_concurrency = Some(4);
        assert_eq!(config.effective_large_bundle_concurrency(), 4);

        config.storage_backend = "sqlite".to_string();
        config.large_bundle_concurrency = Some(0);
        assert_eq!(config.effective_large_bundle_concurrency(), 0);
    }

    #[test]
    fn auto_or_count_parses_auto_zero_and_counts() {
        assert_eq!(parse_auto_or_count("auto"), Ok(0));
        assert_eq!(parse_auto_or_count(" AUTO "), Ok(0));
        assert_eq!(parse_auto_or_count("0"), Ok(0));
        assert_eq!(parse_auto_or_count("4"), Ok(4));
        assert!(parse_auto_or_count("-1").is_err());
        assert!(parse_auto_or_count("many").is_err());
    }

    #[test]
    fn reindex_streams_and_postgres_width_default_to_auto() {
        let config = ServerConfig::try_parse_from(["hfs"]).expect("defaults parse");
        assert_eq!(config.reindex_streams, 0);
        assert_eq!(config.postgres_reindex_width, 0);
        let config = ServerConfig::try_parse_from([
            "hfs",
            "--reindex-streams",
            "1",
            "--postgres-reindex-width",
            "auto",
        ])
        .expect("explicit values parse");
        assert_eq!(config.reindex_streams, 1);
        assert_eq!(config.postgres_reindex_width, 0);
    }

    #[test]
    fn test_default_config() {
        let config = ServerConfig::default();
        assert_eq!(config.port, 8080);
        assert_eq!(config.host, "127.0.0.1");
        assert!(config.enable_cors);
    }

    #[test]
    fn test_socket_addr() {
        let config = ServerConfig {
            port: 3000,
            host: "0.0.0.0".to_string(),
            ..Default::default()
        };
        assert_eq!(config.socket_addr(), "0.0.0.0:3000");

        let ipv6 = ServerConfig {
            port: 3000,
            host: "::1".to_string(),
            ..Default::default()
        };
        assert_eq!(ipv6.socket_addr(), "[::1]:3000");
    }

    #[test]
    fn test_validate_valid() {
        let config = ServerConfig::default();
        assert!(config.validate().is_ok());
    }

    /// `HFS_DEFAULT_TENANT=__system__` is the #317 isolation hole in
    /// configuration shape: the boot path auto-provisions the configured default,
    /// which would put the sentinel in the registry, and every request naming no
    /// tenant would land in the shared tenant. Fail at startup.
    #[test]
    fn test_validate_rejects_reserved_default_tenant() {
        for id in helios_persistence::tenant::RESERVED_TENANT_IDS {
            let config = ServerConfig {
                default_tenant: id.to_string(),
                ..Default::default()
            };
            let errors = config
                .validate()
                .expect_err("a reserved default tenant must fail startup validation");
            assert!(
                errors.iter().any(|e| e.contains("HFS_DEFAULT_TENANT")),
                "expected a HFS_DEFAULT_TENANT error for {id}, got {errors:?}"
            );
        }
    }

    /// The reservation is exact — a merely internal-*looking* default still boots.
    #[test]
    fn test_validate_allows_underscore_prefixed_default_tenant() {
        let config = ServerConfig {
            default_tenant: "__legacy".to_string(),
            ..Default::default()
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_validate_rejects_zero_elasticsearch_max_terms_count() {
        let config = ServerConfig {
            elasticsearch_max_terms_count: 0,
            ..Default::default()
        };
        let errors = config
            .validate()
            .expect_err("a zero terms ceiling must fail startup validation");
        assert!(
            errors.iter().any(|e| e.contains("max terms count")),
            "{errors:?}"
        );
    }

    #[test]
    fn test_validate_rejects_zero_export_max_running_jobs_per_tenant() {
        let config = ServerConfig {
            export_max_running_jobs_per_tenant: Some(0),
            ..Default::default()
        };
        let errors = config
            .validate()
            .expect_err("a zero per-tenant running export job limit must fail startup validation");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("HFS_EXPORT_MAX_RUNNING_JOBS_PER_TENANT")),
            "{errors:?}"
        );
    }

    #[test]
    fn test_validate_sof_peek_settings() {
        let mut config = ServerConfig::default();
        assert!(config.sof_peek_enabled);
        assert_eq!(config.sof_peek_default_wait_secs, 5);
        assert_eq!(config.sof_peek_max_wait_secs, 30);
        assert_eq!(config.sof_peek_max_resources, 50_000);
        assert_eq!(config.sof_peek_max_patients, 1_000);
        assert!(config.validate().is_ok());

        for (mutate, expected) in [
            (
                (|c: &mut ServerConfig| c.sof_peek_default_wait_secs = 0) as fn(&mut ServerConfig),
                "HFS_SOF_PEEK_DEFAULT_WAIT_SECS",
            ),
            (
                (|c: &mut ServerConfig| c.sof_peek_max_wait_secs = 0) as fn(&mut ServerConfig),
                "HFS_SOF_PEEK_MAX_WAIT_SECS",
            ),
            (
                (|c: &mut ServerConfig| c.sof_peek_max_wait_secs = SOF_PEEK_MAX_WAIT_SECS_LIMIT + 1)
                    as fn(&mut ServerConfig),
                "HFS_SOF_PEEK_MAX_WAIT_SECS (3601) cannot exceed 3600",
            ),
            (
                (|c: &mut ServerConfig| c.sof_peek_max_wait_secs = u64::MAX)
                    as fn(&mut ServerConfig),
                "HFS_SOF_PEEK_MAX_WAIT_SECS (18446744073709551615) cannot exceed 3600",
            ),
            (
                (|c: &mut ServerConfig| {
                    c.sof_peek_default_wait_secs = 20;
                    c.sof_peek_max_wait_secs = 10;
                }) as fn(&mut ServerConfig),
                "HFS_SOF_PEEK_DEFAULT_WAIT_SECS",
            ),
            (
                (|c: &mut ServerConfig| c.sof_peek_max_resources = 0) as fn(&mut ServerConfig),
                "HFS_SOF_PEEK_MAX_RESOURCES",
            ),
            (
                (|c: &mut ServerConfig| c.sof_peek_max_patients = 0) as fn(&mut ServerConfig),
                "HFS_SOF_PEEK_MAX_PATIENTS",
            ),
        ] {
            config = ServerConfig::default();
            mutate(&mut config);
            let errors = config
                .validate()
                .expect_err(&format!("expected error mentioning {expected}"));
            assert!(
                errors.iter().any(|e| e.contains(expected)),
                "expected {expected} in {errors:?}"
            );
        }
    }

    #[test]
    fn export_running_jobs_per_tenant_defaults_to_one_below_the_concurrency() {
        let config = ServerConfig::default();
        assert_eq!(config.effective_export_max_running_jobs_per_tenant(), 3);
        assert_eq!(
            config.export_view_timeout(),
            Some(std::time::Duration::from_secs(3600))
        );

        let config = ServerConfig {
            export_max_concurrency: 1,
            export_view_timeout_secs: 0,
            ..Default::default()
        };
        assert_eq!(config.effective_export_max_running_jobs_per_tenant(), 1);
        assert_eq!(config.export_view_timeout(), None);

        let config = ServerConfig {
            export_max_running_jobs_per_tenant: Some(4),
            ..Default::default()
        };
        assert_eq!(config.effective_export_max_running_jobs_per_tenant(), 4);
    }

    #[test]
    fn test_validate_rejects_zero_export_max_jobs_per_tenant() {
        let config = ServerConfig {
            export_max_jobs_per_tenant: 0,
            ..Default::default()
        };
        let errors = config
            .validate()
            .expect_err("a zero per-tenant export job limit must fail startup validation");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("HFS_EXPORT_MAX_JOBS_PER_TENANT")),
            "{errors:?}"
        );
    }

    #[test]
    fn test_validate_rejects_unrecognised_export_sink() {
        let config = ServerConfig {
            export_sink: "aws".to_string(),
            ..Default::default()
        };
        let errors = config
            .validate()
            .expect_err("an unrecognised export sink must fail startup validation");
        assert!(
            errors.iter().any(|e| e.contains("HFS_EXPORT_SINK")),
            "{errors:?}"
        );
    }

    #[test]
    fn test_validate_export_sink_s3_requires_bucket() {
        for bucket in [None, Some("".to_string()), Some("   ".to_string())] {
            let config = ServerConfig {
                export_sink: "s3".to_string(),
                export_s3_bucket: bucket.clone(),
                ..Default::default()
            };
            let errors = config
                .validate()
                .expect_err("s3 sink without a bucket must fail startup validation");
            assert!(
                errors.iter().any(|e| e.contains("HFS_EXPORT_S3_BUCKET")),
                "bucket {bucket:?}: {errors:?}"
            );
        }
    }

    #[test]
    fn test_validate_ignores_export_sink_when_sof_disabled() {
        let config = ServerConfig {
            sof_enabled: false,
            export_sink: "s3".to_string(),
            export_s3_bucket: None,
            export_s3_endpoint: Some("not a url".to_string()),
            ..Default::default()
        };
        assert!(config.validate().is_ok(), "{:?}", config.validate());
    }

    #[test]
    fn test_validate_export_s3_endpoint_must_be_http_url() {
        for endpoint in ["localhost:9000", "ftp://minio:9000", "http://", "not a url"] {
            let config = ServerConfig {
                export_sink: "s3".to_string(),
                export_s3_bucket: Some("hfs-sql-export".to_string()),
                export_s3_endpoint: Some(endpoint.to_string()),
                ..Default::default()
            };
            let errors = config
                .validate()
                .expect_err("a malformed endpoint must fail startup validation");
            assert!(
                errors.iter().any(|e| e.contains("HFS_EXPORT_S3_ENDPOINT")),
                "endpoint {endpoint:?}: {errors:?}"
            );
        }
    }

    #[cfg(feature = "s3")]
    #[test]
    fn test_validate_export_s3_endpoint_accepts_http_url_or_blank() {
        for endpoint in [" http://localhost:9000 ", "https://s3.example.com", "  "] {
            let config = ServerConfig {
                export_sink: "s3".to_string(),
                export_s3_bucket: Some("hfs-sql-export".to_string()),
                export_s3_endpoint: Some(endpoint.to_string()),
                ..Default::default()
            };
            assert!(
                config.validate().is_ok(),
                "endpoint {endpoint:?}: {:?}",
                config.validate()
            );
        }
    }

    #[cfg(feature = "s3")]
    #[test]
    fn test_validate_export_sink_s3_with_bucket_and_whitespace_ok() {
        let config = ServerConfig {
            export_sink: " S3 ".to_string(),
            export_s3_bucket: Some("hfs-sql-export".to_string()),
            ..Default::default()
        };
        assert!(config.validate().is_ok());
    }

    #[cfg(not(feature = "s3"))]
    #[test]
    fn test_validate_export_sink_s3_rejected_without_feature() {
        let config = ServerConfig {
            export_sink: "s3".to_string(),
            export_s3_bucket: Some("hfs-sql-export".to_string()),
            ..Default::default()
        };
        let errors = config
            .validate()
            .expect_err("s3 sink without the s3 feature must fail startup validation");
        assert!(
            errors.iter().any(|e| e.contains("'s3' feature")),
            "{errors:?}"
        );
    }

    #[test]
    fn test_validate_invalid_port() {
        let config = ServerConfig {
            port: 0,
            ..Default::default()
        };
        let result = config.validate();
        assert!(result.is_err());
        assert!(result.unwrap_err().iter().any(|e| e.contains("Port")));
    }

    #[test]
    fn test_validate_invalid_page_sizes() {
        let config = ServerConfig {
            default_page_size: 100,
            max_page_size: 50,
            ..Default::default()
        };
        let result = config.validate();
        assert!(result.is_err());
    }

    #[test]
    fn test_for_testing() {
        let config = ServerConfig::for_testing();
        assert_eq!(config.port, 0);
        assert!(!config.enable_cors);
        assert_eq!(config.default_tenant, "test-tenant");
    }

    #[test]
    fn everything_max_unpaged_defaults_to_10000() {
        let config = ServerConfig::for_testing();
        assert_eq!(config.everything_max_unpaged, 10000);
    }

    #[test]
    fn test_tenant_routing_mode_parse() {
        assert_eq!(
            "header_only".parse::<TenantRoutingMode>().unwrap(),
            TenantRoutingMode::HeaderOnly
        );
        assert_eq!(
            "url_path".parse::<TenantRoutingMode>().unwrap(),
            TenantRoutingMode::UrlPath
        );
        assert_eq!(
            "both".parse::<TenantRoutingMode>().unwrap(),
            TenantRoutingMode::Both
        );
        assert_eq!(
            "HEADER".parse::<TenantRoutingMode>().unwrap(),
            TenantRoutingMode::HeaderOnly
        );
        assert!("invalid".parse::<TenantRoutingMode>().is_err());
    }

    #[test]
    fn update_create_policy_parses_every_form() {
        let set = |types: &[&str]| types.iter().map(|t| t.to_string()).collect();
        for all in ["true", "TRUE", "all", " true "] {
            assert_eq!(all.parse(), Ok(UpdateCreatePolicy::All), "{all}");
        }
        for none in ["false", "False", "none"] {
            assert_eq!(none.parse(), Ok(UpdateCreatePolicy::None), "{none}");
        }
        assert_eq!(
            "only:Patient, Organization".parse(),
            Ok(UpdateCreatePolicy::Only(set(&["Organization", "Patient"])))
        );
        assert_eq!(
            "Except:Patient".parse(),
            Ok(UpdateCreatePolicy::Except(set(&["Patient"])))
        );
    }

    #[test]
    fn update_create_policy_rejects_what_it_cannot_honour() {
        // A misspelt or mis-cased type would otherwise be an entry that never
        // matches, leaving the type the operator named unprotected.
        for bad in [
            "",
            "yes",
            "Patient",
            "only:",
            "except: ,",
            "except:patient",
            "only:Patient,NotAResource",
            "unless:Patient",
        ] {
            assert!(bad.parse::<UpdateCreatePolicy>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn update_create_policy_allows_by_resource_type() {
        let policy = |s: &str| s.parse::<UpdateCreatePolicy>().unwrap();
        assert!(policy("true").allows("Patient"));
        assert!(!policy("false").allows("Patient"));
        assert!(policy("only:Patient").allows("Patient"));
        assert!(!policy("only:Patient").allows("Observation"));
        assert!(!policy("except:Patient").allows("Patient"));
        assert!(policy("except:Patient").allows("Observation"));
        assert!(ServerConfig::default().update_create.allows("Patient"));
    }

    #[test]
    fn update_create_policy_display_round_trips() {
        for value in [
            "true",
            "false",
            "only:Organization,Patient",
            "except:Patient",
        ] {
            let policy: UpdateCreatePolicy = value.parse().unwrap();
            assert_eq!(policy.to_string(), value);
            assert_eq!(policy.to_string().parse(), Ok(policy));
        }
    }

    #[test]
    fn test_tenant_routing_mode_display() {
        assert_eq!(TenantRoutingMode::HeaderOnly.to_string(), "header_only");
        assert_eq!(TenantRoutingMode::UrlPath.to_string(), "url_path");
        assert_eq!(TenantRoutingMode::Both.to_string(), "both");
    }

    #[test]
    fn test_tenant_routing_mode_supports() {
        assert!(TenantRoutingMode::HeaderOnly.supports_header());
        assert!(!TenantRoutingMode::HeaderOnly.supports_url_path());

        assert!(!TenantRoutingMode::UrlPath.supports_header());
        assert!(TenantRoutingMode::UrlPath.supports_url_path());

        assert!(TenantRoutingMode::Both.supports_header());
        assert!(TenantRoutingMode::Both.supports_url_path());
    }

    #[test]
    fn test_storage_backend_mode_parse() {
        assert_eq!(
            "sqlite".parse::<StorageBackendMode>().unwrap(),
            StorageBackendMode::Sqlite
        );
        assert_eq!(
            "sqlite-elasticsearch"
                .parse::<StorageBackendMode>()
                .unwrap(),
            StorageBackendMode::SqliteElasticsearch
        );
        assert_eq!(
            "sqlite-es".parse::<StorageBackendMode>().unwrap(),
            StorageBackendMode::SqliteElasticsearch
        );
        assert_eq!(
            "sqlite_elasticsearch"
                .parse::<StorageBackendMode>()
                .unwrap(),
            StorageBackendMode::SqliteElasticsearch
        );
        assert_eq!(
            "postgres".parse::<StorageBackendMode>().unwrap(),
            StorageBackendMode::Postgres
        );
        assert_eq!(
            "pg".parse::<StorageBackendMode>().unwrap(),
            StorageBackendMode::Postgres
        );
        assert_eq!(
            "postgresql".parse::<StorageBackendMode>().unwrap(),
            StorageBackendMode::Postgres
        );
        assert_eq!(
            "POSTGRES".parse::<StorageBackendMode>().unwrap(),
            StorageBackendMode::Postgres
        );
        assert_eq!(
            "postgres-elasticsearch"
                .parse::<StorageBackendMode>()
                .unwrap(),
            StorageBackendMode::PostgresElasticsearch
        );
        assert_eq!(
            "postgres-es".parse::<StorageBackendMode>().unwrap(),
            StorageBackendMode::PostgresElasticsearch
        );
        assert_eq!(
            "pg-elasticsearch".parse::<StorageBackendMode>().unwrap(),
            StorageBackendMode::PostgresElasticsearch
        );
        assert_eq!(
            "pg-es".parse::<StorageBackendMode>().unwrap(),
            StorageBackendMode::PostgresElasticsearch
        );
        assert_eq!(
            "postgres_elasticsearch"
                .parse::<StorageBackendMode>()
                .unwrap(),
            StorageBackendMode::PostgresElasticsearch
        );
        assert_eq!(
            "mongodb".parse::<StorageBackendMode>().unwrap(),
            StorageBackendMode::MongoDB
        );
        assert_eq!(
            "mongo".parse::<StorageBackendMode>().unwrap(),
            StorageBackendMode::MongoDB
        );
        assert_eq!(
            "MONGODB".parse::<StorageBackendMode>().unwrap(),
            StorageBackendMode::MongoDB
        );
        assert_eq!(
            "mongodb-elasticsearch"
                .parse::<StorageBackendMode>()
                .unwrap(),
            StorageBackendMode::MongoDBElasticsearch
        );
        assert_eq!(
            "mongo-es".parse::<StorageBackendMode>().unwrap(),
            StorageBackendMode::MongoDBElasticsearch
        );
        assert_eq!(
            "mongodb_elasticsearch"
                .parse::<StorageBackendMode>()
                .unwrap(),
            StorageBackendMode::MongoDBElasticsearch
        );
        assert_eq!(
            "s3".parse::<StorageBackendMode>().unwrap(),
            StorageBackendMode::S3
        );
        assert_eq!(
            "objectstore".parse::<StorageBackendMode>().unwrap(),
            StorageBackendMode::S3
        );
        assert_eq!(
            "S3".parse::<StorageBackendMode>().unwrap(),
            StorageBackendMode::S3
        );
        assert_eq!(
            "s3-elasticsearch".parse::<StorageBackendMode>().unwrap(),
            StorageBackendMode::S3Elasticsearch
        );
        assert_eq!(
            "s3-es".parse::<StorageBackendMode>().unwrap(),
            StorageBackendMode::S3Elasticsearch
        );
        assert_eq!(
            "S3-ES".parse::<StorageBackendMode>().unwrap(),
            StorageBackendMode::S3Elasticsearch
        );
        assert!("invalid".parse::<StorageBackendMode>().is_err());
    }

    #[test]
    fn test_storage_backend_mode_display() {
        assert_eq!(StorageBackendMode::Sqlite.to_string(), "sqlite");
        assert_eq!(
            StorageBackendMode::SqliteElasticsearch.to_string(),
            "sqlite-elasticsearch"
        );
        assert_eq!(StorageBackendMode::Postgres.to_string(), "postgres");
        assert_eq!(
            StorageBackendMode::PostgresElasticsearch.to_string(),
            "postgres-elasticsearch"
        );
        assert_eq!(StorageBackendMode::MongoDB.to_string(), "mongodb");
        assert_eq!(
            StorageBackendMode::MongoDBElasticsearch.to_string(),
            "mongodb-elasticsearch"
        );
        assert_eq!(StorageBackendMode::S3.to_string(), "s3");
        assert_eq!(
            StorageBackendMode::S3Elasticsearch.to_string(),
            "s3-elasticsearch"
        );
    }

    #[test]
    fn test_storage_backend_mode_primary_backend_kind() {
        assert_eq!(
            StorageBackendMode::Sqlite.primary_backend_kind(),
            BackendKind::Sqlite
        );
        assert_eq!(
            StorageBackendMode::SqliteElasticsearch.primary_backend_kind(),
            BackendKind::Sqlite
        );
        assert_eq!(
            StorageBackendMode::Postgres.primary_backend_kind(),
            BackendKind::Postgres
        );
        assert_eq!(
            StorageBackendMode::PostgresElasticsearch.primary_backend_kind(),
            BackendKind::Postgres
        );
        assert_eq!(
            StorageBackendMode::MongoDB.primary_backend_kind(),
            BackendKind::MongoDB
        );
        assert_eq!(
            StorageBackendMode::MongoDBElasticsearch.primary_backend_kind(),
            BackendKind::MongoDB
        );
        assert_eq!(
            StorageBackendMode::S3.primary_backend_kind(),
            BackendKind::S3
        );
        assert_eq!(
            StorageBackendMode::S3Elasticsearch.primary_backend_kind(),
            BackendKind::S3
        );
    }

    #[test]
    fn test_storage_backend_mode_from_config() {
        let config = ServerConfig::default();
        assert_eq!(
            config.storage_backend_mode().unwrap(),
            StorageBackendMode::Sqlite
        );
    }

    #[test]
    fn test_multitenancy_config_default() {
        let config = MultitenancyConfig::default();
        assert_eq!(config.routing_mode, TenantRoutingMode::HeaderOnly);
        assert!(!config.strict_validation);
    }

    /// `HFS_JWT_TENANT_CLAIM` never reached the bearer provider; a deployment
    /// that set it to name its claim kept reading `tenant_id`, and every token
    /// without that claim landed in the default tenant. Refused at startup.
    #[test]
    fn a_set_dead_tenant_claim_variable_is_a_startup_error() {
        assert_eq!(dead_tenant_claim_variable(None), None);
        let error = dead_tenant_claim_variable(Some("org".into())).expect("refused");
        assert!(error.contains("HFS_JWT_TENANT_CLAIM"), "{error}");
        assert!(error.contains("HFS_AUTH_TENANT_CLAIM"), "{error}");
    }

    #[test]
    fn an_unparsable_setting_fails_startup_naming_it_and_its_value() {
        let env = EnvSettings::from_pairs([
            ("HFS_BULK_SUBMIT_MAX_MANIFEST_BYTES", "64MiB"),
            ("HFS_BULK_EXPORT_WORKER_CONCURRENCY", "1_000"),
            ("HFS_BULK_SUBMIT_BATCH_SIZE", "4294967296"),
            ("HFS_VALIDATION_TERMINOLOGY_TIMEOUT_MS", ""),
            ("HFS_VALIDATION_CONSTRAINTS", "yes"),
            ("HFS_TENANT_ROUTING_MODE", "path_only"),
        ]);
        let error = ServerConfig::finish_parsed_with(ServerConfig::default(), env)
            .expect_err("refused")
            .to_string();
        for expected in [
            r#"HFS_BULK_SUBMIT_MAX_MANIFEST_BYTES="64MiB" is not a non-negative integer"#,
            r#"HFS_BULK_EXPORT_WORKER_CONCURRENCY="1_000" is not an integer from 0 to 4294967295"#,
            r#"HFS_BULK_SUBMIT_BATCH_SIZE="4294967296" is not an integer from 0 to 4294967295"#,
            r#"HFS_VALIDATION_TERMINOLOGY_TIMEOUT_MS="" is not a non-negative integer"#,
            r#"HFS_VALIDATION_CONSTRAINTS="yes" is not a boolean (true, false, 1 or 0)"#,
            r#"HFS_TENANT_ROUTING_MODE="path_only" is not a tenant routing mode"#,
        ] {
            assert!(error.contains(expected), "{expected}\nin\n{error}");
        }
    }

    #[test]
    fn the_reference_policy_is_a_list_of_the_capability_statement_codes() {
        let policy = |value: &str| {
            ServerConfig::finish_parsed_with(
                ServerConfig::default(),
                EnvSettings::from_pairs([("HFS_REFERENCE_POLICY", value)]),
            )
            .map(|config| config.reference_policy)
        };
        let of = |enforced, local| ReferencePolicyConfig { enforced, local };
        assert!(ServerConfig::default().reference_policy.is_off());
        for (value, expected) in [
            ("off", of(false, false)),
            ("", of(false, false)),
            ("enforced", of(true, false)),
            ("local", of(false, true)),
            (" Enforced , local ", of(true, true)),
        ] {
            assert_eq!(policy(value).expect(value), expected, "{value:?}");
        }
        assert_eq!(of(true, true).codes(), ["enforced", "local"]);
        for value in ["enforce", "resolves", "off,enforced", "enforced;local"] {
            let error = policy(value).expect_err(value).to_string();
            assert!(
                error.contains(&format!("HFS_REFERENCE_POLICY={value:?} is not off")),
                "{error}"
            );
        }
    }

    #[test]
    fn set_settings_are_read_and_unset_ones_keep_their_default() {
        let env = EnvSettings::from_pairs([
            ("HFS_BULK_SUBMIT_MAX_MANIFEST_BYTES", "1048576"),
            ("HFS_BULK_EXPORT_WORKER_CONCURRENCY", "3"),
            ("HFS_BULK_EXPORT_ENABLED", "0"),
            ("HFS_VALIDATION_CONSTRAINTS", "FALSE"),
            ("HFS_VALIDATION_CONSTRAINT_BUDGET_MS", "0"),
            ("HFS_TENANT_STRICT_VALIDATION", "True"),
            ("HFS_TENANT_ROUTING_MODE", "url_path"),
        ]);
        let config = ServerConfig::finish_parsed_with(ServerConfig::default(), env)
            .expect("a valid configuration");
        assert_eq!(config.bulk_submit.max_manifest_bytes, 1_048_576);
        assert_eq!(config.bulk_export.worker_concurrency, 3);
        assert!(!config.bulk_export.enabled);
        assert!(!config.validation.constraints);
        assert_eq!(config.validation.constraint_budget_ms, 0);
        assert!(config.multitenancy.strict_validation);
        assert_eq!(config.multitenancy.routing_mode, TenantRoutingMode::UrlPath);
        assert_eq!(
            config.bulk_submit.batch_size,
            BulkSubmitConfig::default().batch_size
        );
        assert_eq!(
            config.validation.terminology_timeout_ms,
            ValidationConfig::default().terminology_timeout_ms
        );
    }

    // ── validate() – max_body_size == 0 ───────────────────────────

    #[test]
    fn test_validate_max_body_size_zero() {
        let config = ServerConfig {
            max_body_size: 0,
            ..Default::default()
        };
        let result = config.validate();
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors.iter().any(|e| e.contains("body size")));
    }

    // ── validate() – request_timeout == 0 ────────────────────────

    #[test]
    fn test_validate_request_timeout_zero() {
        let config = ServerConfig {
            request_timeout: 0,
            ..Default::default()
        };
        let result = config.validate();
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors.iter().any(|e| e.contains("timeout")));
    }

    // ── validate() – batch_max_concurrency == 0 ──────────────────

    /// A zero bound would make `buffered(0)` poll nothing, hanging every batch
    /// request until the timeout — the exact symptom the bound exists to
    /// remove. The batch handler clamps defensively as well, but the operator
    /// should be told at startup rather than by a stalled request.
    #[test]
    fn test_validate_batch_concurrency_zero() {
        let config = ServerConfig {
            batch_max_concurrency: 0,
            ..Default::default()
        };
        let result = config.validate();
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors.iter().any(|e| e.contains("Batch max concurrency")));
    }

    // ── dashboard_reconcile_interval_secs (#1078) ────────────────

    /// A zero interval would spin the dashboard's reconcile loop, so it is
    /// rejected at startup; the defaults agree with the CLI default.
    #[test]
    fn test_validate_dashboard_reconcile_interval_zero() {
        assert_eq!(
            ServerConfig::default().dashboard_reconcile_interval_secs,
            30
        );
        assert_eq!(
            ServerConfig::for_testing().dashboard_reconcile_interval_secs,
            30
        );
        let config = ServerConfig {
            dashboard_reconcile_interval_secs: 0,
            ..Default::default()
        };
        let errors = config.validate().unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e == "Dashboard reconcile interval cannot be 0")
        );
    }

    #[test]
    fn test_cli_dashboard_reconcile_interval_parses() {
        let parsed = ServerConfig::try_parse_from(["rest-server"]).unwrap();
        assert_eq!(parsed.dashboard_reconcile_interval_secs, 30);
        let parsed = ServerConfig::try_parse_from([
            "rest-server",
            "--dashboard-reconcile-interval-secs",
            "5",
        ])
        .unwrap();
        assert_eq!(parsed.dashboard_reconcile_interval_secs, 5);
        assert!(
            ServerConfig::try_parse_from([
                "rest-server",
                "--dashboard-reconcile-interval-secs",
                "soon"
            ])
            .is_err()
        );
    }

    // ── dashboard_refresh_secs / dashboard_idle_refresh_secs (#1078) ──

    /// The defaults agree with the CLI defaults, and validate.
    #[test]
    fn test_dashboard_refresh_defaults() {
        for config in [ServerConfig::default(), ServerConfig::for_testing()] {
            assert_eq!(config.dashboard_refresh_secs, 5);
            assert_eq!(config.dashboard_idle_refresh_secs, 10);
        }
        assert!(ServerConfig::default().validate().is_ok());
        // Equal cadences are allowed.
        let config = ServerConfig {
            dashboard_refresh_secs: 1,
            dashboard_idle_refresh_secs: 1,
            ..Default::default()
        };
        assert!(config.validate().is_ok());
    }

    /// A zero moving cadence would have the page poll continuously.
    #[test]
    fn test_validate_dashboard_refresh_zero() {
        let config = ServerConfig {
            dashboard_refresh_secs: 0,
            ..Default::default()
        };
        let errors = config.validate().unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e == "Dashboard refresh interval cannot be 0")
        );
    }

    /// A zero settled cadence is rejected on its own, not as an ordering error.
    #[test]
    fn test_validate_dashboard_idle_refresh_zero() {
        let config = ServerConfig {
            dashboard_idle_refresh_secs: 0,
            ..Default::default()
        };
        let errors = config.validate().unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e == "Dashboard idle refresh interval cannot be 0")
        );
        assert!(!errors.iter().any(|e| e.contains("greater than or equal")));
    }

    /// A settled page must never poll faster than a moving one.
    #[test]
    fn test_validate_dashboard_idle_refresh_below_moving() {
        let config = ServerConfig {
            dashboard_refresh_secs: 10,
            dashboard_idle_refresh_secs: 5,
            ..Default::default()
        };
        let errors = config.validate().unwrap_err();
        assert!(errors.iter().any(|e| e
            == "Dashboard idle refresh interval (5) must be greater than or equal to the dashboard refresh interval (10)"));
    }

    #[test]
    fn test_cli_dashboard_refresh_parses() {
        let parsed = ServerConfig::try_parse_from(["rest-server"]).unwrap();
        assert_eq!(parsed.dashboard_refresh_secs, 5);
        assert_eq!(parsed.dashboard_idle_refresh_secs, 10);
        let parsed = ServerConfig::try_parse_from([
            "rest-server",
            "--dashboard-refresh-secs",
            "1",
            "--dashboard-idle-refresh-secs",
            "2",
        ])
        .unwrap();
        assert_eq!(parsed.dashboard_refresh_secs, 1);
        assert_eq!(parsed.dashboard_idle_refresh_secs, 2);
        assert!(
            ServerConfig::try_parse_from(["rest-server", "--dashboard-refresh-secs", "soon"])
                .is_err()
        );
        assert!(
            ServerConfig::try_parse_from(["rest-server", "--dashboard-idle-refresh-secs", "-1"])
                .is_err()
        );
    }

    // ── validate() – default_page_size == 0 ──────────────────────

    #[test]
    fn test_validate_default_page_size_zero() {
        let config = ServerConfig {
            default_page_size: 0,
            max_page_size: 100,
            ..Default::default()
        };
        let result = config.validate();
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors.iter().any(|e| e.contains("page size")));
    }

    // ── validate() – multiple errors at once ─────────────────────

    #[test]
    fn test_validate_multiple_errors() {
        let config = ServerConfig {
            max_body_size: 0,
            request_timeout: 0,
            default_page_size: 0,
            ..Default::default()
        };
        let result = config.validate();
        assert!(result.is_err());
        let errors = result.unwrap_err();
        // At least the three errors above should be present
        assert!(errors.len() >= 3);
    }

    /// The body limit default is 128 MiB (#1662) on every construction path,
    /// so the CLI, `Default` and `for_testing()` cannot drift apart.
    #[test]
    fn test_max_body_size_default_is_128_mib() {
        let parsed = ServerConfig::try_parse_from(["rest-server"]).unwrap();
        for config in [parsed, ServerConfig::default(), ServerConfig::for_testing()] {
            assert_eq!(config.max_body_size, 128 * 1024 * 1024);
        }
    }

    /// Multi-table clinical code prefiltering is opt-in on every construction
    /// path, and `HFS_SOF_MULTITABLE_PREFILTER` parses boolean values identically
    /// to its `HFS_SOF_*` siblings (`HFS_SOF_ENABLED`, `HFS_SOF_RUNNER_HEADER`,
    /// `HFS_SOF_PEEK_ENABLED`: accepting only `"true"` and `"false"`).
    #[test]
    fn test_sof_multitable_prefilter_is_off_unless_asked_for() {
        use clap::CommandFactory;
        use std::ffi::OsStr;

        let parsed = ServerConfig::try_parse_from(["rest-server"]).unwrap();
        for config in [parsed, ServerConfig::default(), ServerConfig::for_testing()] {
            assert!(!config.sof_multitable_prefilter);
        }

        let cli_on =
            ServerConfig::try_parse_from(["rest-server", "--sof-multitable-prefilter"]).unwrap();
        assert!(cli_on.sof_multitable_prefilter);

        let cmd = ServerConfig::command();
        let multitable_arg = cmd
            .get_arguments()
            .find(|a| a.get_id() == "sof_multitable_prefilter")
            .expect("sof_multitable_prefilter arg");
        let sibling_arg = cmd
            .get_arguments()
            .find(|a| a.get_id() == "sof_runner_header")
            .expect("sof_runner_header arg");
        assert_eq!(
            multitable_arg.get_env(),
            Some(OsStr::new("HFS_SOF_MULTITABLE_PREFILTER"))
        );
        assert_eq!(
            format!("{:?}", multitable_arg.get_action()),
            format!("{:?}", sibling_arg.get_action()),
            "HFS_SOF_MULTITABLE_PREFILTER action must match HFS_SOF_RUNNER_HEADER"
        );
        assert_eq!(
            multitable_arg.get_value_parser().type_id(),
            sibling_arg.get_value_parser().type_id(),
            "HFS_SOF_MULTITABLE_PREFILTER value parser must match HFS_SOF_RUNNER_HEADER"
        );

        let parse_with_same_value_parser = |arg_id: &'static str, flag: &str, raw: &str| {
            cmd.clone()
                .mut_arg(arg_id, |a| a.action(clap::ArgAction::Set))
                .try_get_matches_from(["rest-server", flag, raw])
                .map(|m| m.get_flag(arg_id))
        };

        for (raw, expected) in [("true", true), ("false", false)] {
            let val = parse_with_same_value_parser(
                "sof_multitable_prefilter",
                "--sof-multitable-prefilter",
                raw,
            )
            .unwrap_or_else(|e| panic!("expected '{raw}' to parse as {expected}: {e}"));
            assert_eq!(val, expected, "raw={raw:?}");

            let sibling =
                parse_with_same_value_parser("sof_runner_header", "--sof-runner-header", raw)
                    .unwrap_or_else(|e| panic!("sibling '{raw}' failed: {e}"));
            assert_eq!(val, sibling, "raw={raw:?} must match sibling");
        }
        for rejected in [
            "TRUE", "FALSE", "1", "0", "yes", "no", "y", "n", "t", "f", "on", "off", "", "maybe",
            "2", "disabled",
        ] {
            assert!(
                parse_with_same_value_parser(
                    "sof_multitable_prefilter",
                    "--sof-multitable-prefilter",
                    rejected,
                )
                .is_err(),
                "expected '{rejected}' to be rejected like other HFS_SOF_* bool flags"
            );
            assert!(
                parse_with_same_value_parser("sof_runner_header", "--sof-runner-header", rejected)
                    .is_err(),
                "sibling HFS_SOF_RUNNER_HEADER should also reject '{rejected}'"
            );
        }
    }

    /// Scalar-prefix `forEach` fusion is opt-in on every construction path, so
    /// a server that never sets `HFS_SOF_PG_SCALAR_FOREACH_FUSION` compiles
    /// ViewDefinitions with per-segment lateral unnests.
    #[test]
    fn test_sof_pg_scalar_foreach_fusion_is_off_unless_asked_for() {
        let parsed = ServerConfig::try_parse_from(["rest-server"]).unwrap();
        for config in [parsed, ServerConfig::default(), ServerConfig::for_testing()] {
            assert!(!config.sof_pg_scalar_foreach_fusion);
        }

        for truthy in ["true", "TRUE", "1", "yes", "y", "t", "on"] {
            let opted_in = ServerConfig::try_parse_from([
                "rest-server",
                "--sof-pg-scalar-foreach-fusion",
                truthy,
            ])
            .unwrap_or_else(|e| panic!("expected '{truthy}' to parse as true: {e}"));
            assert!(opted_in.sof_pg_scalar_foreach_fusion, "{truthy}");
        }
        for falsy in ["false", "FALSE", "0", "no", "n", "f", "off"] {
            let opted_out = ServerConfig::try_parse_from([
                "rest-server",
                "--sof-pg-scalar-foreach-fusion",
                falsy,
            ])
            .unwrap_or_else(|e| panic!("expected '{falsy}' to parse as false: {e}"));
            assert!(!opted_out.sof_pg_scalar_foreach_fusion, "{falsy}");
        }
        for invalid in ["", "maybe", "2", "disabled"] {
            assert!(
                ServerConfig::try_parse_from([
                    "rest-server",
                    "--sof-pg-scalar-foreach-fusion",
                    invalid
                ])
                .is_err(),
                "expected invalid value '{invalid}' to be rejected"
            );
        }
    }

    /// SELECT-subquery decorrelation is opt-in on every construction path, so
    /// a server that never sets `HFS_SOF_PG_DECORRELATE` runs each SQL Query
    /// as written.
    #[test]
    fn test_sof_pg_decorrelate_is_off_unless_asked_for() {
        let parsed = ServerConfig::try_parse_from(["rest-server"]).unwrap();
        for config in [parsed, ServerConfig::default(), ServerConfig::for_testing()] {
            assert!(!config.sof_pg_decorrelate);
        }

        for truthy in ["true", "TRUE", "1", "yes", "y", "t", "on"] {
            let opted_in =
                ServerConfig::try_parse_from(["rest-server", "--sof-pg-decorrelate", truthy])
                    .unwrap_or_else(|e| panic!("expected '{truthy}' to parse as true: {e}"));
            assert!(opted_in.sof_pg_decorrelate, "{truthy}");
        }
        for falsy in ["false", "FALSE", "0", "no", "n", "f", "off"] {
            let opted_out =
                ServerConfig::try_parse_from(["rest-server", "--sof-pg-decorrelate", falsy])
                    .unwrap_or_else(|e| panic!("expected '{falsy}' to parse as false: {e}"));
            assert!(!opted_out.sof_pg_decorrelate, "{falsy}");
        }
        for invalid in ["", "maybe", "2", "disabled"] {
            assert!(
                ServerConfig::try_parse_from(["rest-server", "--sof-pg-decorrelate", invalid])
                    .is_err(),
                "expected invalid value '{invalid}' to be rejected"
            );
        }
    }

    // ── Elasticsearch client / rebuild knobs (#1125) ──────────────

    /// Every default reproduces today's behavior, except the reindex byte cap
    /// (32 MiB, #1499) and the bulk concurrency (4, #1749 — both intentional,
    /// not regressions): a 30 s client timeout, the 1000-row deferred rebuild
    /// page, and no rebuild refresh override (unset = no per-request refresh).
    #[test]
    fn test_elasticsearch_rebuild_knob_defaults() {
        let parsed = ServerConfig::try_parse_from(["rest-server"]).unwrap();
        for config in [parsed, ServerConfig::default(), ServerConfig::for_testing()] {
            assert_eq!(config.elasticsearch_request_timeout_ms, 30_000);
            assert_eq!(config.elasticsearch_bulk_max_bytes, 10 * 1024 * 1024);
            assert_eq!(config.elasticsearch_reindex_refresh, None);
            assert_eq!(config.reindex_batch_size, 1000);
            assert_eq!(config.reindex_batch_bytes, 32 * 1024 * 1024);
            assert!(
                config.reindex_prefetch,
                "HFS_REINDEX_PREFETCH is on by default (#1250)"
            );
            assert_eq!(config.elasticsearch_bulk_concurrency, 4);
        }
    }

    /// The CLI default of the rebuild page is the persistence constant the
    /// deferred rebuild used before it was configurable.
    #[test]
    fn test_reindex_batch_size_default_matches_the_deferred_rebuild_page() {
        assert_eq!(
            ServerConfig::default().reindex_batch_size,
            helios_persistence::search::DEFERRED_REINDEX_BATCH_SIZE
        );
    }

    #[test]
    fn test_cli_elasticsearch_rebuild_knobs_parse() {
        let parsed = ServerConfig::try_parse_from([
            "rest-server",
            "--elasticsearch-request-timeout-ms",
            "120000",
            "--elasticsearch-bulk-max-bytes",
            "1048576",
            "--elasticsearch-reindex-refresh",
            "false",
            "--reindex-batch-size",
            "250",
            "--reindex-prefetch",
            "off",
        ])
        .unwrap();
        assert_eq!(parsed.elasticsearch_request_timeout_ms, 120_000);
        assert_eq!(parsed.elasticsearch_bulk_max_bytes, 1_048_576);
        assert_eq!(
            parsed.elasticsearch_reindex_refresh.as_deref(),
            Some("false")
        );
        assert_eq!(parsed.reindex_batch_size, 250);
        assert!(!parsed.reindex_prefetch);
        assert!(parsed.validate().is_ok());

        for (flag, value) in [
            ("--elasticsearch-request-timeout-ms", "soon"),
            ("--elasticsearch-bulk-max-bytes", "-1"),
            ("--reindex-batch-size", "many"),
            ("--reindex-prefetch", "sideways"),
        ] {
            assert!(
                ServerConfig::try_parse_from(["rest-server", flag, value]).is_err(),
                "{flag} {value}"
            );
        }
    }

    #[test]
    fn test_validate_rejects_zero_elasticsearch_rebuild_knobs() {
        for (config, message) in [
            (
                ServerConfig {
                    elasticsearch_request_timeout_ms: 0,
                    ..Default::default()
                },
                "Elasticsearch request timeout cannot be 0",
            ),
            (
                ServerConfig {
                    elasticsearch_bulk_max_bytes: 0,
                    ..Default::default()
                },
                "Elasticsearch bulk max bytes cannot be 0",
            ),
            (
                ServerConfig {
                    reindex_batch_size: 0,
                    ..Default::default()
                },
                "Reindex batch size cannot be 0",
            ),
        ] {
            let errors = config.validate().unwrap_err();
            assert!(errors.iter().any(|e| e == message), "{errors:?}");
        }
    }

    // ── full_base_url() ───────────────────────────────────────────

    #[test]
    fn test_full_base_url() {
        let config = ServerConfig {
            base_url: "https://fhir.example.com".to_string(),
            ..Default::default()
        };
        assert_eq!(config.full_base_url(), "https://fhir.example.com");
    }

    #[test]
    fn test_full_base_url_default() {
        let config = ServerConfig::default();
        assert_eq!(config.full_base_url(), "http://localhost:8080");
    }

    #[test]
    fn test_public_base_url_normalization() {
        for (input, expected) in [
            ("http://example.test/", "http://example.test"),
            ("https://example.test/fhir///", "https://example.test/fhir"),
            ("http://127.0.0.1:9000/", "http://127.0.0.1:9000"),
            ("http://[::1]:9000/fhir/", "http://[::1]:9000/fhir"),
        ] {
            let mut config = ServerConfig {
                base_url: input.to_string(),
                ..Default::default()
            };
            config.normalize_public_base_url().unwrap();
            assert_eq!(config.base_url, expected, "{input}");
        }
    }

    #[test]
    fn test_cli_public_base_url_parser_is_fallible_and_normalizes() {
        let config = ServerConfig::try_parse_from([
            "rest-server",
            "--base-url",
            "https://fhir.example.test/fhir/",
        ])
        .unwrap();
        assert_eq!(config.base_url, "https://fhir.example.test/fhir");

        assert!(
            ServerConfig::try_parse_from(["rest-server", "--base-url", "ftp://fhir.example.test"])
                .is_err()
        );
    }

    #[test]
    fn test_public_base_url_validation_rejects_unsafe_shapes() {
        for value in [
            "fhir.example.test",
            "ftp://fhir.example.test",
            "http:///fhir",
            "http://@fhir.example.test",
            "http://user@fhir.example.test",
            "http://user:pass@fhir.example.test",
            "http://fhir.example.test?tenant=acme",
            "http://fhir.example.test#metadata",
        ] {
            let config = ServerConfig {
                base_url: value.to_string(),
                ..Default::default()
            };
            assert!(config.validate().is_err(), "{value}");
        }
    }

    #[test]
    fn test_finish_parsed_normalizes_and_validates() {
        let config = ServerConfig {
            base_url: "https://fhir.example.test/root/".to_string(),
            ..Default::default()
        };
        assert_eq!(
            ServerConfig::finish_parsed(config).unwrap().base_url,
            "https://fhir.example.test/root"
        );

        let invalid_url = ServerConfig {
            base_url: "not-a-url".to_string(),
            ..Default::default()
        };
        assert!(ServerConfig::finish_parsed(invalid_url).is_err());

        let invalid_config = ServerConfig {
            port: 0,
            ..Default::default()
        };
        assert!(ServerConfig::finish_parsed(invalid_config).is_err());
    }

    #[test]
    fn test_loopback_public_base_warning() {
        let cases = [
            ("127.0.0.1", 8080, "http://localhost:8080", false),
            ("localhost", 8080, "http://localhost:8080", false),
            ("::1", 8080, "http://[::1]:8080", false),
            ("[::1]", 8080, "http://[::1]:8080", false),
            ("0.0.0.0", 8080, "http://localhost:8080", true),
            ("::", 8080, "http://127.0.0.1:8080", true),
            ("192.0.2.10", 8080, "http://[::1]:8080", true),
            ("127.0.0.1", 18080, "http://localhost:8080", true),
            ("0.0.0.0", 18080, "http://localhost:8080", true),
        ];

        for (host, port, base_url, warns) in cases {
            let config = ServerConfig {
                host: host.to_string(),
                port,
                base_url: base_url.to_string(),
                ..Default::default()
            };
            assert_eq!(
                config.loopback_public_base_warning().is_some(),
                warns,
                "host={host} port={port} base={base_url}"
            );
        }

        let public = ServerConfig {
            host: "0.0.0.0".to_string(),
            base_url: "https://fhir.example.test".to_string(),
            ..Default::default()
        };
        assert!(public.loopback_public_base_warning().is_none());
    }

    #[test]
    fn test_default_fhir_version_provenance() {
        // The CLI value wins over the built-in default, whatever the build enables.
        let version = FhirVersion::default_enabled();
        let (config, implicit) = ServerConfig::try_parse_from_with_provenance([
            "rest-server",
            "--default-fhir-version",
            version.as_str(),
        ])
        .unwrap();
        assert_eq!(config.default_fhir_version, version);
        assert!(
            !implicit,
            "an explicit --default-fhir-version is not implicit"
        );

        // With nothing on the command line the value is the built-in default,
        // unless the environment sets it (then it is not implicit either).
        let (config, implicit) =
            ServerConfig::try_parse_from_with_provenance(["rest-server"]).unwrap();
        if std::env::var_os("HFS_DEFAULT_FHIR_VERSION").is_none() {
            assert!(implicit, "no flag and no env var is the built-in default");
            assert_eq!(config.default_fhir_version, FhirVersion::default_enabled());
        } else {
            assert!(!implicit, "HFS_DEFAULT_FHIR_VERSION is an explicit choice");
        }
    }

    #[test]
    fn test_implicit_default_fhir_version_error() {
        let config = ServerConfig::default();
        // Only an implicit default can be an error, in every build.
        assert!(config.implicit_default_fhir_version_error(false).is_none());
        // This unit-test module needs `R4`, and a build with R4 never errors
        // (the build without R4 is covered by tests/fhir_version_coverage.rs).
        assert!(config.implicit_default_fhir_version_error(true).is_none());
    }

    // The decision helper takes plain version names, so these run in every
    // build, including the default R4 build where the error never fires.

    #[test]
    fn test_implicit_default_fhir_version_error_for_r4b_r5() {
        let error = implicit_default_fhir_version_error_for(&["R4B", "R5"], true)
            .expect("an implicit default without R4 is an error");
        assert!(
            error.contains("This build enables: R4B, R5."),
            "message must list the enabled versions: {error}"
        );
        assert!(
            error.contains("HFS_DEFAULT_FHIR_VERSION"),
            "message must name the setting to choose: {error}"
        );
    }

    #[test]
    fn test_implicit_default_fhir_version_error_for_r4b_r5_r6() {
        let error = implicit_default_fhir_version_error_for(&["R4B", "R5", "R6"], true)
            .expect("an implicit default without R4 is an error");
        assert!(
            error.contains("This build enables: R4B, R5, R6."),
            "message must list every enabled version: {error}"
        );
    }

    #[test]
    fn test_implicit_default_fhir_version_error_for_explicit_choice() {
        assert!(implicit_default_fhir_version_error_for(&["R4B", "R5"], false).is_none());
    }

    #[test]
    fn test_implicit_default_fhir_version_error_for_r4_present() {
        assert!(implicit_default_fhir_version_error_for(&["R4", "R5"], true).is_none());
    }

    #[test]
    fn test_implicit_default_fhir_version_error_for_single_version() {
        assert!(implicit_default_fhir_version_error_for(&["R4B"], true).is_none());
    }

    // ── multitenancy() accessor ───────────────────────────────────

    #[test]
    fn test_multitenancy_accessor() {
        let config = ServerConfig::default();
        let mt = config.multitenancy();
        assert_eq!(mt.routing_mode, TenantRoutingMode::HeaderOnly);
    }

    // ── StorageBackendMode::default() ─────────────────────────────

    #[test]
    fn test_storage_backend_mode_default() {
        let mode = StorageBackendMode::default();
        assert_eq!(mode, StorageBackendMode::Sqlite);
    }

    // ── TenantRoutingMode::default() ──────────────────────────────

    #[test]
    fn test_tenant_routing_mode_default() {
        let mode = TenantRoutingMode::default();
        assert_eq!(mode, TenantRoutingMode::HeaderOnly);
    }

    // ── Alias parsing variations ──────────────────────────────────

    #[test]
    fn test_tenant_routing_mode_aliases() {
        // headeronly / header
        assert_eq!(
            "headeronly".parse::<TenantRoutingMode>().unwrap(),
            TenantRoutingMode::HeaderOnly
        );
        assert_eq!(
            "header".parse::<TenantRoutingMode>().unwrap(),
            TenantRoutingMode::HeaderOnly
        );
        // urlpath / url / path
        assert_eq!(
            "urlpath".parse::<TenantRoutingMode>().unwrap(),
            TenantRoutingMode::UrlPath
        );
        assert_eq!(
            "url".parse::<TenantRoutingMode>().unwrap(),
            TenantRoutingMode::UrlPath
        );
        assert_eq!(
            "path".parse::<TenantRoutingMode>().unwrap(),
            TenantRoutingMode::UrlPath
        );
        // combined
        assert_eq!(
            "combined".parse::<TenantRoutingMode>().unwrap(),
            TenantRoutingMode::Both
        );
    }

    #[test]
    fn test_tenant_routing_mode_invalid() {
        assert!("unknown_mode".parse::<TenantRoutingMode>().is_err());
    }

    // ── MultitenancyConfig struct field behaviour (without env) ──

    #[test]
    fn test_multitenancy_config_strict_validation_field() {
        // Test the struct directly, avoiding env-var parallelism issues.
        let config = MultitenancyConfig {
            routing_mode: TenantRoutingMode::UrlPath,
            strict_validation: true,
            ..Default::default()
        };
        assert_eq!(config.routing_mode, TenantRoutingMode::UrlPath);
        assert!(config.strict_validation);
    }

    #[test]
    fn test_multitenancy_config_from_env_routing_mode_parsed() {
        // Parse the routing mode value the same way from_env does, without
        // touching global env state.
        let result: Result<TenantRoutingMode, _> = "url_path".parse();
        assert_eq!(result.unwrap(), TenantRoutingMode::UrlPath);
    }

    #[test]
    fn test_multitenancy_strict_validation_string_parsing() {
        // Mirror the logic inside MultitenancyConfig::from_env.
        let parse_strict = |s: &str| -> bool { s.to_lowercase() == "true" || s == "1" };
        assert!(parse_strict("true"));
        assert!(parse_strict("TRUE"));
        assert!(parse_strict("1"));
        assert!(!parse_strict("false"));
        assert!(!parse_strict("0"));
        assert!(!parse_strict("yes"));
    }

    // ── storage_backend_mode() – invalid value ────────────────────

    #[test]
    fn test_storage_backend_mode_invalid_returns_error() {
        let config = ServerConfig {
            storage_backend: "unknown_backend".to_string(),
            ..Default::default()
        };
        assert!(config.storage_backend_mode().is_err());
    }

    // ── BulkExportConfig::validate ────────────────────────────────

    #[test]
    fn test_bulk_export_config_default_is_valid() {
        assert!(BulkExportConfig::default().validate().is_ok());
    }

    #[test]
    fn test_bulk_export_config_s3_output_requires_bucket() {
        let cfg = BulkExportConfig {
            output_backend: "s3".to_string(),
            s3_bucket: None,
            ..BulkExportConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("S3_BUCKET")));
    }

    #[test]
    fn test_bulk_export_config_local_fs_requires_access_token() {
        let cfg = BulkExportConfig {
            output_backend: "local-fs".to_string(),
            requires_access_token: "false".to_string(),
            ..BulkExportConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("local-fs")));
    }

    #[test]
    fn test_bulk_export_config_zero_heartbeat_interval() {
        let cfg = BulkExportConfig {
            heartbeat_interval_secs: 0,
            ..BulkExportConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("HEARTBEAT_INTERVAL")));
    }

    #[test]
    fn test_bulk_export_config_lease_must_exceed_heartbeat() {
        let cfg = BulkExportConfig {
            lease_duration_secs: 10,
            heartbeat_interval_secs: 20,
            ..BulkExportConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("LEASE_DURATION")));
    }

    #[test]
    fn test_bulk_export_config_invalid_since_newly_added() {
        let cfg = BulkExportConfig {
            since_newly_added: "maybe".to_string(),
            ..BulkExportConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("SINCE_NEWLY_ADDED")));
    }

    // ── BulkSubmitConfig::validate ────────────────────────────────

    #[test]
    fn test_bulk_submit_config_default_is_valid() {
        assert!(BulkSubmitConfig::default().validate().is_ok());
    }

    #[test]
    fn test_bulk_submit_encrypted_memory_budget_defaults_to_four_ceilings() {
        let cfg = BulkSubmitConfig {
            max_encrypted_file_bytes: 1000,
            ..BulkSubmitConfig::default()
        };
        assert_eq!(cfg.effective_encrypted_memory_budget_bytes(), 4000);
        let cfg = BulkSubmitConfig {
            max_encrypted_file_bytes: 1000,
            encrypted_memory_budget_bytes: 9000,
            ..BulkSubmitConfig::default()
        };
        assert_eq!(cfg.effective_encrypted_memory_budget_bytes(), 9000);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_bulk_submit_encrypted_memory_budget_below_one_file_is_invalid() {
        let cfg = BulkSubmitConfig {
            max_encrypted_file_bytes: 1000,
            encrypted_memory_budget_bytes: 3999,
            ..BulkSubmitConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_BUDGET_BYTES")),
            "{errs:?}"
        );
        let cfg = BulkSubmitConfig {
            max_encrypted_file_bytes: 1000,
            encrypted_memory_budget_bytes: 4000,
            ..BulkSubmitConfig::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_bulk_submit_encrypted_memory_wait_timeout_default_and_zero() {
        let cfg = BulkSubmitConfig::default();
        assert_eq!(cfg.encrypted_memory_wait_timeout_secs, 600);
        assert_eq!(
            cfg.encrypted_memory_wait_timeout_secs, cfg.encrypted_file_fetch_timeout_secs,
            "by default a file may wait as long as the file ahead of it may download"
        );

        let cfg = BulkSubmitConfig {
            encrypted_memory_wait_timeout_secs: 0,
            ..BulkSubmitConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_WAIT_TIMEOUT")),
            "{errs:?}"
        );

        let cfg = BulkSubmitConfig {
            encrypted_memory_wait_timeout_secs: 1,
            ..BulkSubmitConfig::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_bulk_submit_config_invalid_output_backend() {
        let cfg = BulkSubmitConfig {
            output_backend: "gcs".to_string(),
            ..BulkSubmitConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("OUTPUT_BACKEND")));
    }

    #[test]
    fn test_bulk_submit_config_receipt_mode() {
        use helios_persistence::core::BulkSubmitReceiptMode;

        let default = BulkSubmitConfig::default();
        assert_eq!(default.receipt_mode, "all");
        assert_eq!(default.parsed_receipt_mode(), BulkSubmitReceiptMode::All);

        let cfg = BulkSubmitConfig {
            receipt_mode: "errors_only".to_string(),
            ..BulkSubmitConfig::default()
        };
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.parsed_receipt_mode(), BulkSubmitReceiptMode::ErrorsOnly);

        let cfg = BulkSubmitConfig {
            receipt_mode: "none".to_string(),
            ..BulkSubmitConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("RECEIPT_MODE")));
    }

    #[test]
    fn test_bulk_submit_config_record_changes_default_and_env() {
        let default = BulkSubmitConfig::default();
        assert!(default.record_changes);

        assert!(!default.chunked_purge);
        assert!(!default.skip_null_purge_updates);
        let mut env = EnvSettings::from_pairs([
            ("HFS_BULK_SUBMIT_RECORD_CHANGES", "false"),
            ("HFS_BULK_SUBMIT_CHUNKED_PURGE", "true"),
            ("HFS_BULK_SUBMIT_SKIP_NULL_PURGE_UPDATES", "true"),
        ]);
        let cfg = BulkSubmitConfig::read_env(&mut env, BulkSubmitConfig::default());
        assert!(!cfg.record_changes);
        assert!(cfg.chunked_purge);
        assert!(cfg.skip_null_purge_updates);
        assert!(cfg.validate().is_ok());

        let mut env_unset = EnvSettings::from_pairs([] as [(&str, &str); 0]);
        assert!(
            BulkSubmitConfig::read_env(&mut env_unset, BulkSubmitConfig::default()).record_changes
        );
    }

    #[test]
    fn test_bulk_submit_config_s3_output_requires_bucket() {
        let cfg = BulkSubmitConfig {
            output_backend: "s3".to_string(),
            s3_bucket: None,
            ..BulkSubmitConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("S3_BUCKET")));
    }

    #[test]
    fn test_bulk_submit_config_s3_output_with_bucket_ok() {
        let cfg = BulkSubmitConfig {
            output_backend: "s3".to_string(),
            s3_bucket: Some("my-bucket".to_string()),
            ..BulkSubmitConfig::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_bulk_submit_config_invalid_requires_access_token() {
        let cfg = BulkSubmitConfig {
            requires_access_token: "maybe".to_string(),
            ..BulkSubmitConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("REQUIRES_ACCESS_TOKEN")));
    }

    #[test]
    fn test_bulk_submit_config_local_fs_requires_access_token_false_invalid() {
        let cfg = BulkSubmitConfig {
            output_backend: "local-fs".to_string(),
            requires_access_token: "false".to_string(),
            ..BulkSubmitConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("local-fs")));
    }

    #[test]
    fn test_bulk_submit_config_invalid_signing_alg() {
        let cfg = BulkSubmitConfig {
            signing_alg: "HS256".to_string(),
            ..BulkSubmitConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("SIGNING_ALG")));
    }

    #[test]
    fn test_bulk_submit_config_trusted_providers_must_be_origins() {
        let cfg = BulkSubmitConfig {
            trusted_providers: vec![
                "https://auth.example.org".to_string(),
                "https://files.example.org/bulk".to_string(),
            ],
            ..BulkSubmitConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("HFS_BULK_SUBMIT_TRUSTED_PROVIDERS")
                    && e.contains("https://files.example.org/bulk")),
            "{errs:?}"
        );

        let cfg = BulkSubmitConfig {
            trusted_providers: vec![
                "https://auth.example.org".to_string(),
                "https://files.example.org:8443".to_string(),
            ],
            ..BulkSubmitConfig::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_bulk_submit_config_trusted_providers_accept_destinations_per_provider() {
        let cfg = BulkSubmitConfig {
            trusted_providers: vec![
                "https://auth.a.example=>https://fhir.a.example|https://files.a.example"
                    .to_string(),
                "https://auth.b.example".to_string(),
            ],
            ..BulkSubmitConfig::default()
        };
        assert!(cfg.validate().is_ok());

        for entry in [
            "https://auth.a.example=>",
            "https://auth.a.example=>https://files.a.example/bulk",
        ] {
            let cfg = BulkSubmitConfig {
                trusted_providers: vec![entry.to_string()],
                ..BulkSubmitConfig::default()
            };
            let errs = cfg.validate().unwrap_err();
            assert!(
                errs.iter()
                    .any(|e| e.contains("HFS_BULK_SUBMIT_TRUSTED_PROVIDERS")),
                "{entry}: {errs:?}"
            );
        }
    }

    #[test]
    fn test_bulk_submit_config_provider_tenants_must_name_an_origin_and_a_tenant() {
        for (entry, reason) in [
            ("https://p.example", "is not origin=tenant1|tenant2"),
            ("https://p.example=", "names no tenant"),
            ("https://p.example/fhir?a=t1", "has a query or fragment"),
        ] {
            let cfg = BulkSubmitConfig {
                provider_tenants: vec![entry.to_string()],
                ..BulkSubmitConfig::default()
            };
            let errs = cfg.validate().unwrap_err();
            assert!(
                errs.iter()
                    .any(|e| e.contains("HFS_BULK_SUBMIT_PROVIDER_TENANTS") && e.contains(reason)),
                "{entry}: {errs:?}"
            );
        }
        let cfg = BulkSubmitConfig {
            provider_tenants: vec![
                "https://p.example=t1|t2".to_string(),
                "https://auth.p.example:8443=t1".to_string(),
                "https://p.example/org-a=t3".to_string(),
            ],
            ..BulkSubmitConfig::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn a_malformed_provider_clients_entry_fails_startup() {
        for (raw, reason) in [
            ("https://p.example", "is not location=client1|client2"),
            ("https://p.example=", "names no client"),
            ("https://p.example/fhir?a=c1", "has a query or fragment"),
        ] {
            let env = EnvSettings::from_pairs([("HFS_BULK_SUBMIT_PROVIDER_CLIENTS", raw)]);
            let error = ServerConfig::finish_parsed_with(ServerConfig::default(), env)
                .expect_err("refused")
                .to_string();
            assert!(
                error.contains("HFS_BULK_SUBMIT_PROVIDER_CLIENTS is invalid")
                    && error.contains(reason),
                "{raw}: {error}"
            );
        }
    }

    #[test]
    fn the_provider_clients_are_read_as_comma_separated_entries() {
        let env = EnvSettings::from_pairs([(
            "HFS_BULK_SUBMIT_PROVIDER_CLIENTS",
            " https://ehr.example/org-a=client-a|client-b,,https://lab.example=client-c ",
        )]);
        let config = ServerConfig::finish_parsed_with(ServerConfig::default(), env)
            .expect("a valid configuration");
        assert_eq!(
            config.bulk_submit.provider_clients,
            [
                "https://ehr.example/org-a=client-a|client-b",
                "https://lab.example=client-c"
            ]
        );
        assert!(BulkSubmitConfig::default().provider_clients.is_empty());
    }

    #[test]
    fn a_malformed_submitter_mapping_fails_startup() {
        for (raw, reason) in [
            ("client-a", "is not client=system|value"),
            ("=http://ehr|ehr-1", "names no client"),
            ("client-a=ehr-1", "names no submitter system|value"),
            ("client-a=http://ehr|", "names no submitter value"),
        ] {
            let env = EnvSettings::from_pairs([("HFS_BULK_SUBMIT_SUBMITTERS", raw)]);
            let error = ServerConfig::finish_parsed_with(ServerConfig::default(), env)
                .expect_err("refused")
                .to_string();
            assert!(
                error.contains("HFS_BULK_SUBMIT_SUBMITTERS is invalid") && error.contains(reason),
                "{raw}: {error}"
            );
        }
    }

    #[test]
    fn test_bulk_submit_outbound_oauth_without_auth_needs_the_opt_in() {
        let outbound = BulkSubmitConfig {
            client_id: Some("hfs-client".to_string()),
            private_key: Some("pem".to_string()),
            provider_tenants: vec!["https://p.example=t1".to_string()],
            ..BulkSubmitConfig::default()
        };
        let err = outbound.check_outbound_oauth_auth(false).unwrap_err();
        assert!(
            err.contains("HFS_BULK_SUBMIT_ALLOW_OUTBOUND_OAUTH_WITHOUT_AUTH"),
            "{err}"
        );
        assert!(err.contains("authentication is disabled"), "{err}");
        assert!(outbound.check_outbound_oauth_auth(true).is_ok());

        let opted_in = BulkSubmitConfig {
            allow_outbound_oauth_without_auth: true,
            ..outbound
        };
        assert!(opted_in.check_outbound_oauth_auth(false).is_ok());
        assert!(opted_in.check_outbound_oauth_auth(true).is_ok());
    }

    #[test]
    fn test_bulk_submit_without_an_outbound_identity_starts_without_auth() {
        assert!(
            BulkSubmitConfig::default()
                .check_outbound_oauth_auth(false)
                .is_ok()
        );
        for cfg in [
            BulkSubmitConfig {
                client_id: Some("hfs-client".to_string()),
                ..BulkSubmitConfig::default()
            },
            BulkSubmitConfig {
                private_key: Some("pem".to_string()),
                ..BulkSubmitConfig::default()
            },
        ] {
            assert!(cfg.check_outbound_oauth_auth(false).is_ok());
        }
    }

    #[test]
    fn the_submitter_mapping_is_read_as_comma_separated_entries() {
        let env = EnvSettings::from_pairs([(
            "HFS_BULK_SUBMIT_SUBMITTERS",
            " client-a=http://ehr|ehr-1, client-a=http://ehr|ehr-2,,client-b=|lab ",
        )]);
        let config = ServerConfig::finish_parsed_with(ServerConfig::default(), env)
            .expect("a valid configuration");
        assert_eq!(
            config.bulk_submit.submitters,
            [
                "client-a=http://ehr|ehr-1",
                "client-a=http://ehr|ehr-2",
                "client-b=|lab"
            ]
        );
        assert!(BulkSubmitConfig::default().submitters.is_empty());
    }

    #[test]
    fn test_bulk_submit_config_rs384_signing_alg_ok() {
        let cfg = BulkSubmitConfig {
            signing_alg: "RS384".to_string(),
            ..BulkSubmitConfig::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_bulk_submit_config_zero_worker_concurrency() {
        let cfg = BulkSubmitConfig {
            worker_concurrency: 0,
            ..BulkSubmitConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("WORKER_CONCURRENCY")));
    }

    #[test]
    fn test_bulk_config_zero_max_concurrent_anonymous() {
        let export = BulkExportConfig {
            max_concurrent_anonymous: 0,
            ..BulkExportConfig::default()
        };
        let errs = export.validate().unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("HFS_BULK_EXPORT_MAX_CONCURRENT_ANONYMOUS")),
            "{errs:?}"
        );

        let submit = BulkSubmitConfig {
            max_concurrent_anonymous: 0,
            ..BulkSubmitConfig::default()
        };
        let errs = submit.validate().unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("HFS_BULK_SUBMIT_MAX_CONCURRENT_ANONYMOUS")),
            "{errs:?}"
        );
    }

    #[test]
    fn test_bulk_submit_config_zero_max_queued_manifests_per_submission() {
        let submit = BulkSubmitConfig {
            max_queued_manifests_per_submission: 0,
            ..BulkSubmitConfig::default()
        };
        let errs = submit.validate().unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("HFS_BULK_SUBMIT_MAX_QUEUED_MANIFESTS_PER_SUBMISSION")),
            "{errs:?}"
        );
    }

    #[test]
    fn test_validate_rejects_zero_export_max_jobs_anonymous() {
        let config = ServerConfig {
            export_max_jobs_anonymous: 0,
            ..Default::default()
        };
        let errors = config
            .validate()
            .expect_err("a zero anonymous export job limit must fail startup validation");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("HFS_EXPORT_MAX_JOBS_ANONYMOUS")),
            "{errors:?}"
        );
    }

    #[test]
    fn test_bulk_submit_config_zero_max_concurrent_per_tenant() {
        let cfg = BulkSubmitConfig {
            max_concurrent_per_tenant: 0,
            ..BulkSubmitConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("MAX_CONCURRENT_PER_TENANT")));
    }

    /// #1127: the batch size the engine has always used stays the default
    /// now that the knob reaches it, and the ingest-tuning knobs keep the
    /// measured defaults with index-during-ingest and skip-unchanged off.
    #[test]
    fn removed_index_during_ingest_maps_to_the_defer_flag() {
        // Unset: no error.
        assert!(removed_index_during_ingest_error(None).is_none());
        // `true`/`1` meant index during ingest → DEFER_INDEXING=false.
        for raw in ["true", "1", " TRUE "] {
            let e = removed_index_during_ingest_error(Some(raw)).expect("removed var errors");
            assert!(
                e.contains("HFS_BULK_SUBMIT_DEFER_INDEXING=false"),
                "{raw}: {e}"
            );
        }
        // anything else meant the deferred rebuild → DEFER_INDEXING=true (default).
        for raw in ["false", "0", "no"] {
            let e = removed_index_during_ingest_error(Some(raw)).expect("removed var errors");
            assert!(
                e.contains("HFS_BULK_SUBMIT_DEFER_INDEXING=true"),
                "{raw}: {e}"
            );
        }
    }

    /// `DEFER_INDEXING` defaults by deployment (#1749): `true` where the
    /// primary owns search, `false` where an Elasticsearch secondary serves
    /// it; an explicit `HFS_BULK_SUBMIT_DEFER_INDEXING` wins either way.
    #[test]
    fn test_bulk_submit_defer_indexing_defaults_to_index_during_ingest_on_es_composites() {
        for mode in [
            StorageBackendMode::Sqlite,
            StorageBackendMode::Postgres,
            StorageBackendMode::MongoDB,
            StorageBackendMode::S3,
        ] {
            assert!(!mode.offloads_search(), "{mode}");
            assert!(
                BulkSubmitConfig::defaults_for(Some(mode)).defer_indexing,
                "{mode}"
            );
        }
        for mode in [
            StorageBackendMode::SqliteElasticsearch,
            StorageBackendMode::PostgresElasticsearch,
            StorageBackendMode::MongoDBElasticsearch,
            StorageBackendMode::S3Elasticsearch,
        ] {
            assert!(mode.offloads_search(), "{mode}");
            let defaults = BulkSubmitConfig::defaults_for(Some(mode));
            assert!(!defaults.defer_indexing, "{mode}");
            assert!(defaults.validate().is_ok(), "{mode}");
        }
        assert!(BulkSubmitConfig::defaults_for(None).defer_indexing);
        assert!(BulkSubmitConfig::default().defer_indexing);

        // The env loader takes the unset value from the given defaults.
        let from_es = BulkSubmitConfig::from_env_with_defaults(BulkSubmitConfig::defaults_for(
            Some(StorageBackendMode::PostgresElasticsearch),
        ));
        let from_pg = BulkSubmitConfig::from_env_with_defaults(BulkSubmitConfig::defaults_for(
            Some(StorageBackendMode::Postgres),
        ));
        match std::env::var("HFS_BULK_SUBMIT_DEFER_INDEXING") {
            Ok(set) => {
                let explicit = matches!(set.to_lowercase().as_str(), "true" | "1");
                assert_eq!(from_es.defer_indexing, explicit);
                assert_eq!(from_pg.defer_indexing, explicit);
            }
            Err(_) => {
                assert!(!from_es.defer_indexing);
                assert!(from_pg.defer_indexing);
            }
        }
    }

    #[test]
    fn test_bulk_submit_config_ingest_tuning_defaults() {
        let cfg = BulkSubmitConfig::default();
        assert_eq!(cfg.batch_size, 1000);
        assert_eq!(cfg.fetch_read_timeout_secs, 60);
        assert_eq!(cfg.sizing_timeout_secs, 60);
        assert!(!cfg.skip_unchanged);
        assert_eq!(
            (cfg.index_queue, cfg.index_concurrency, cfg.index_coalesce),
            (16, 4, 4)
        );
        assert_eq!(cfg.index_max_wait_secs, 30);
        assert_eq!(
            (
                cfg.index_page_bytes,
                cfg.index_queue_bytes,
                cfg.index_in_flight_bytes
            ),
            (32 << 20, 64 << 20, 32 << 20)
        );
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_bulk_submit_config_zero_ingest_tuning_knobs_rejected() {
        let cfg = BulkSubmitConfig {
            fetch_read_timeout_secs: 0,
            sizing_timeout_secs: 0,
            index_queue: 0,
            index_concurrency: 0,
            index_coalesce: 0,
            index_max_wait_secs: 0,
            ..BulkSubmitConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        for knob in [
            "FETCH_READ_TIMEOUT",
            "SIZING_TIMEOUT",
            "INDEX_QUEUE",
            "INDEX_CONCURRENCY",
            "INDEX_COALESCE",
            "INDEX_MAX_WAIT",
        ] {
            assert!(errs.iter().any(|e| e.contains(knob)), "{knob}: {errs:?}");
        }
    }

    #[test]
    fn test_bulk_submit_config_min_stream_rate() {
        let cfg = BulkSubmitConfig::default();
        assert_eq!(
            (cfg.min_stream_bytes_per_sec, cfg.min_stream_window_secs),
            (1024, 120)
        );

        let off = BulkSubmitConfig {
            min_stream_bytes_per_sec: 0,
            ..BulkSubmitConfig::default()
        };
        assert!(off.validate().is_ok());

        let no_window = BulkSubmitConfig {
            min_stream_window_secs: 0,
            ..BulkSubmitConfig::default()
        };
        let errs = no_window.validate().unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("HFS_BULK_SUBMIT_MIN_STREAM_WINDOW")),
            "{errs:?}"
        );
    }

    #[test]
    fn test_bulk_submit_config_zero_batch_size() {
        let cfg = BulkSubmitConfig {
            batch_size: 0,
            ..BulkSubmitConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("BATCH_SIZE")));
    }

    #[test]
    fn test_bulk_submit_config_zero_heartbeat_interval() {
        let cfg = BulkSubmitConfig {
            heartbeat_interval_secs: 0,
            ..BulkSubmitConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("HEARTBEAT_INTERVAL")));
    }

    #[test]
    fn test_bulk_submit_pre_ingest_retry_after_defaults_short_and_inside_the_rate_limit() {
        let cfg = BulkSubmitConfig::default();
        assert_eq!(cfg.effective_pre_ingest_retry_after_secs(), 10);
        assert!(cfg.effective_pre_ingest_retry_after_secs() < cfg.retry_after_secs);
        // 10 polls per 60s window: one poll every 6s is the fastest allowed.
        assert!(cfg.effective_pre_ingest_retry_after_secs() >= 6);
    }

    #[test]
    fn test_bulk_submit_pre_ingest_retry_after_never_exceeds_the_ingest_cadence() {
        let cfg = BulkSubmitConfig {
            retry_after_secs: 5,
            pre_ingest_retry_after_secs: 10,
            poll_rate_limit: 0,
            ..BulkSubmitConfig::default()
        };
        assert_eq!(cfg.effective_pre_ingest_retry_after_secs(), 5);
    }

    #[test]
    fn test_bulk_submit_pre_ingest_retry_after_respects_the_poll_rate_floor() {
        let cfg = BulkSubmitConfig {
            pre_ingest_retry_after_secs: 1,
            poll_rate_limit: 7,
            poll_rate_window_secs: 60,
            ..BulkSubmitConfig::default()
        };
        // ceil(60 / 7) = 9 — rounded up so an obedient client never lands
        // an 8th poll inside the window.
        assert_eq!(cfg.effective_pre_ingest_retry_after_secs(), 9);

        let unlimited = BulkSubmitConfig {
            pre_ingest_retry_after_secs: 1,
            poll_rate_limit: 0,
            ..BulkSubmitConfig::default()
        };
        assert_eq!(unlimited.effective_pre_ingest_retry_after_secs(), 1);

        let zero = BulkSubmitConfig {
            pre_ingest_retry_after_secs: 0,
            poll_rate_limit: 0,
            ..BulkSubmitConfig::default()
        };
        assert_eq!(zero.effective_pre_ingest_retry_after_secs(), 1, "never 0");
    }

    #[test]
    fn test_bulk_submit_config_lease_must_exceed_heartbeat() {
        let cfg = BulkSubmitConfig {
            lease_duration_secs: 10,
            heartbeat_interval_secs: 20,
            ..BulkSubmitConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("LEASE_DURATION")));
    }

    #[test]
    fn test_bulk_submit_config_max_manifest_files_defaults_to_10000_and_rejects_zero() {
        let cfg = BulkSubmitConfig::default();
        assert_eq!(cfg.max_manifest_files, 10_000);
        assert!(cfg.validate().is_ok());

        let cfg = BulkSubmitConfig {
            max_manifest_files: 0,
            ..BulkSubmitConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("HFS_BULK_SUBMIT_MAX_MANIFEST_FILES")),
            "{errs:?}"
        );
    }

    #[test]
    fn test_bulk_submit_config_max_manifest_secs_is_off_unless_set_and_rejects_zero() {
        let cfg = BulkSubmitConfig::default();
        assert_eq!(cfg.max_manifest_secs, None);
        assert!(cfg.validate().is_ok());

        let unset = BulkSubmitConfig::read_env(
            &mut EnvSettings::from_pairs(std::iter::empty::<(&str, &str)>()),
            BulkSubmitConfig::default(),
        );
        assert_eq!(unset.max_manifest_secs, None);

        let mut env = EnvSettings::from_pairs([("HFS_BULK_SUBMIT_MAX_MANIFEST_SECS", "7200")]);
        let set = BulkSubmitConfig::read_env(&mut env, BulkSubmitConfig::default());
        assert_eq!(set.max_manifest_secs, Some(7200));
        assert!(set.validate().is_ok());
        assert!(env.into_errors().is_empty());

        let mut env = EnvSettings::from_pairs([("HFS_BULK_SUBMIT_MAX_MANIFEST_SECS", "2h")]);
        let unreadable = BulkSubmitConfig::read_env(&mut env, BulkSubmitConfig::default());
        assert_eq!(unreadable.max_manifest_secs, None);
        let errors = env.into_errors();
        assert!(
            errors.iter().any(|e| {
                e.contains(
                    r#"HFS_BULK_SUBMIT_MAX_MANIFEST_SECS="2h" is not a non-negative integer"#,
                )
            }),
            "{errors:?}"
        );

        let mut env = EnvSettings::from_pairs([("HFS_BULK_SUBMIT_MAX_MANIFEST_SECS", "0")]);
        let zero = BulkSubmitConfig::read_env(&mut env, BulkSubmitConfig::default());
        assert_eq!(zero.max_manifest_secs, Some(0));
        let errs = zero.validate().unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("HFS_BULK_SUBMIT_MAX_MANIFEST_SECS")),
            "{errs:?}"
        );
    }

    #[test]
    fn test_bulk_submit_config_zero_cleanup_interval() {
        let cfg = BulkSubmitConfig {
            cleanup_interval_secs: 0,
            ..BulkSubmitConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("CLEANUP_INTERVAL")));
    }

    #[test]
    fn test_bulk_submit_config_collects_multiple_errors() {
        let cfg = BulkSubmitConfig {
            output_backend: "bogus".to_string(),
            signing_alg: "bogus".to_string(),
            worker_concurrency: 0,
            batch_size: 0,
            ..BulkSubmitConfig::default()
        };
        let errs = cfg.validate().unwrap_err();
        assert!(errs.len() >= 4);
    }

    #[test]
    fn test_server_config_validate_propagates_bulk_submit_errors() {
        let mut config = ServerConfig::default();
        config.bulk_submit.signing_alg = "nope".to_string();
        let errs = config.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("SIGNING_ALG")));
    }

    // ── display for StorageBackendMode ────────────────────────────

    #[test]
    fn test_storage_backend_mode_display_all_variants() {
        // Already partially tested, but ensure every variant round-trips
        for (variant, expected) in [
            (StorageBackendMode::Sqlite, "sqlite"),
            (
                StorageBackendMode::SqliteElasticsearch,
                "sqlite-elasticsearch",
            ),
            (StorageBackendMode::Postgres, "postgres"),
            (
                StorageBackendMode::PostgresElasticsearch,
                "postgres-elasticsearch",
            ),
            (StorageBackendMode::MongoDB, "mongodb"),
            (
                StorageBackendMode::MongoDBElasticsearch,
                "mongodb-elasticsearch",
            ),
            (StorageBackendMode::S3, "s3"),
            (StorageBackendMode::S3Elasticsearch, "s3-elasticsearch"),
        ] {
            assert_eq!(variant.to_string(), expected);
            assert_eq!(expected.parse::<StorageBackendMode>().unwrap(), variant);
        }
    }

    // ── bulk submit file fan-out (#942) ───────────────────────────

    #[test]
    fn sqlite_ignores_the_configured_file_concurrency() {
        let cfg = BulkSubmitConfig {
            file_concurrency: 8,
            ..Default::default()
        };
        // File fan-out is not supported on the single-writer backend.
        assert_eq!(cfg.effective_file_concurrency(BackendKind::Sqlite), 1);
        // Concurrent-writer backends keep the operator's value.
        assert_eq!(cfg.effective_file_concurrency(BackendKind::Postgres), 8);
        assert_eq!(cfg.effective_file_concurrency(BackendKind::MongoDB), 8);
        assert_eq!(cfg.effective_file_concurrency(BackendKind::S3), 8);
    }

    #[test]
    fn effective_file_concurrency_never_drops_below_one() {
        let cfg = BulkSubmitConfig {
            file_concurrency: 0,
            ..Default::default()
        };
        assert_eq!(cfg.effective_file_concurrency(BackendKind::Sqlite), 1);
        assert_eq!(cfg.effective_file_concurrency(BackendKind::Postgres), 1);
    }

    #[test]
    fn bulk_submit_file_concurrency_default_is_one() {
        assert_eq!(BulkSubmitConfig::default().file_concurrency, 1);
    }

    // ── Secrets stay out of `--help` and `Debug` (#2149) ─────────────

    /// Every argument whose environment value can carry a credential.
    const SECRET_ENV_ARGS: &[&str] = &[
        "HFS_DATABASE_URL",
        "HFS_ELASTICSEARCH_NODES",
        "HFS_ELASTICSEARCH_PASSWORD",
        "HFS_NL_SEARCH_API_KEY",
        "HFS_NL_SEARCH_BASE_URL",
        "HFS_EXPORT_S3_ENDPOINT",
        "HFS_TERMINOLOGY_SERVER",
    ];

    #[test]
    fn help_hides_the_values_of_secret_environment_variables() {
        let command = ServerConfig::command();
        for name in SECRET_ENV_ARGS {
            let arg = command
                .get_arguments()
                .find(|arg| arg.get_env().is_some_and(|env| env == *name))
                .unwrap_or_else(|| panic!("no argument reads {name}"));
            assert!(
                arg.is_hide_env_values_set(),
                "`hfs --help` would print the value of {name}"
            );
        }
    }

    #[test]
    fn debug_redacts_server_config_secrets() {
        let config = ServerConfig {
            storage_backend: "postgres".to_string(),
            database_url: Some("postgres://hfs:DB-SECRET@db.internal:5432/hfs".to_string()),
            elasticsearch_nodes: "https://elastic:NODE-SECRET@es1:9200, https://es2:9200"
                .to_string(),
            elasticsearch_username: Some("elastic".to_string()),
            elasticsearch_password: Some("ES-PASSWORD-SECRET".to_string()),
            nl_search_api_key: Some("sk-NL-KEY-SECRET".to_string()),
            nl_search_base_url: "https://llm-proxy.internal?key=NL-URL-SECRET".to_string(),
            export_s3_endpoint: Some("http://minio:9000?X-Amz-Signature=S3-SECRET".to_string()),
            terminology_server: Some("https://u:TX-SECRET@hts.internal:8090".to_string()),
            bulk_submit: BulkSubmitConfig {
                client_id: Some("hfs-client".to_string()),
                private_key: Some("-----BEGIN PRIVATE KEY----- PRIVATE-SECRET".to_string()),
                decryption_key: Some("{\"d\":\"DECRYPTION-SECRET\"}".to_string()),
                secrets_key: Some("SEALING-SECRET-0123456789abcdef0123456789".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        for debug in [format!("{config:?}"), format!("{config:#?}")] {
            assert!(!debug.contains("SECRET"), "secret in Debug output: {debug}");
            for kept in [
                "es1:9200",
                "es2:9200",
                "elastic",
                "llm-proxy.internal",
                "minio:9000",
                "hts.internal:8090",
                "hfs-client",
                "[redacted]",
            ] {
                assert!(debug.contains(kept), "`{kept}` missing from {debug}");
            }
        }
    }

    #[test]
    fn debug_shows_a_sqlite_database_path() {
        let config = ServerConfig {
            database_url: Some("./data/fhir.db".to_string()),
            ..Default::default()
        };
        assert!(format!("{config:?}").contains("./data/fhir.db"));
    }
}

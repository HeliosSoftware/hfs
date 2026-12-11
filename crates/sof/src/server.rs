//! # SQL-on-FHIR Server Implementation
//!
//! This module provides a stateless HTTP server implementation for the [SQL-on-FHIR
//! specification](http://hl7.org/fhir/uv/sql-on-fhir),
//! enabling HTTP-based access to ViewDefinition transformation capabilities.  Use this module
//! if you need a stateless, simple web service for SQL-on-FHIR implementations.  Should you
//! need to perform SQL-on-FHIR transformations using server-stored ViewDefinitions and
//! server-stored FHIR data, use the full capabilities of the Helios FHIR Server in the [hfs](../hfs/index.html) module.
//!
//! ## Features
//!
//! - **HTTP API**: RESTful endpoints for ViewDefinition execution
//! - **CapabilityStatement**: Discovery endpoint for server capabilities
//! - **ViewDefinition Runner**: Synchronous execution of ViewDefinitions
//! - **Multi-format Output**: Support for CSV, JSON, and NDJSON responses
//! - **FHIR Version Support**: Handle requests for any supported FHIR version
//! - **Error Handling**: Comprehensive HTTP error responses with FHIR OperationOutcome
//! - **Configurable CORS**: Full control over CORS origins, methods, and headers
//! - **Parquet Support**: Advanced Parquet configuration with automatic file splitting
//! - **Streaming Response**: Chunked transfer encoding for large datasets
//! - **ZIP Archive**: Automatic ZIP packaging when multiple Parquet files are generated
//!
//! ## API Endpoints
//!
//! ```text
//! GET /metadata
//!   Returns: CapabilityStatement
//!
//! GET /OperationDefinition/sof-sql-run
//!   Returns: this server's $sql-run OperationDefinition, declaring the
//!            subset of parameters it supports (base = the guide's definition)
//!
//! POST /$sql-run
//!   Body: Parameters resource containing the subject and data
//!   Query Parameters (except the subject trio, patient, group, resource):
//!     _format: Output format - application/json, application/x-ndjson, text/csv, application/octet-stream (parquet)
//!     header: CSV header control - true (default), false (only applies to CSV format)
//!     source: Data source (type: string) - Not yet supported
//!     _limit: Limits the number of results (1-10000)
//!     _since: Return resources modified at or after this time (RFC3339 format)
//!     maxFileSize: Maximum Parquet file size in MB (10-10000) - splits into multiple files if exceeded
//!     rowGroupSize: Parquet row group size in MB (64-1024, default: 256)
//!     pageSize: Parquet page size in KB (64-8192, default: 1024)
//!     compression: Parquet compression (none, snappy, gzip, lz4, brotli, zstd, default: snappy)
//!   Body Parameters (in FHIR Parameters resource):
//!     _format: Output format (type: code or string)
//!     header: CSV header control (type: boolean)
//!     subjectCanonical: Canonical URL of the subject - not supported (stateless)
//!     subjectReference: Literal location of the subject - not supported (stateless)
//!     subjectResource: The ViewDefinition to execute, supplied inline
//!     patient: Filter by patient (type: Reference)
//!     group: Filter by group (type: Reference) - Not yet supported
//!     source: Data source (type: string) - Not yet supported
//!     _limit: Result limit (type: integer)
//!     _since: Modification time filter (type: instant)
//!     resource: FHIR resources to transform (type: Resource)
//!     maxFileSize: Maximum Parquet file size in MB (type: integer)
//!     rowGroupSize: Parquet row group size in MB (type: integer)
//!     pageSize: Parquet page size in KB (type: integer)
//!     compression: Parquet compression algorithm (type: code or string)
//!   Returns: Transformed data in requested format
//!
//! ```
//!
//! ## Configuration
//!
//! The server supports configuration through both command-line arguments and environment variables:
//!
//! - `SOF_SERVER_PORT` / `--port`: Server port (default: 8080)
//! - `SOF_SERVER_HOST` / `--host`: Server host (default: 127.0.0.1)
//! - `SOF_ALLOWED_HOSTS` / `--allowed-hosts`: Host names requests may be addressed to,
//!   comma-separated, `*` for any; a request whose `Host` names another host gets 421.
//!   Empty (default): only the loopback names on a loopback bind, no check on any other bind.
//!   More than one `Host` header gets 400, whatever this is set to
//! - `SOF_LOG_LEVEL` / `--log-level`: Log level (default: info)
//! - `SOF_MAX_BODY_SIZE` / `--max-body-size`: Max request size in bytes (default: 10MB).
//!   Applies to the decompressed body for compressed requests.
//! - `SOF_REQUEST_TIMEOUT` / `--request-timeout`: Request timeout in seconds (default: 30)
//! - `SOF_ENABLE_CORS` / `--enable-cors`: Enable CORS (default: true)
//! - `SOF_CORS_ORIGINS` / `--cors-origins`: Allowed origins, comma-separated (default: *)
//! - `SOF_CORS_METHODS` / `--cors-methods`: Allowed methods, comma-separated (default: *)
//! - `SOF_CORS_HEADERS` / `--cors-headers`: Allowed headers, comma-separated (default: *)
//! - `SOF_TERMINOLOGY_SERVER` / `--terminology-server`: Terminology server URL for FHIRPath functions
//! - `SOF_SERVER_SOURCE_PREFIXES` / `--source-prefixes`: URL prefixes a `$sql-run` `source` may name, comma-separated; unset, `source` is refused (501)
//! - `SOF_SERVER_SOURCE_MAX_BYTES` / `--source-max-bytes`: Largest `source` loaded, in bytes (default: 104857600; `0` is no limit)
//! - `SOF_SERVER_API_TOKEN` / `--api-token`: Bearer token every route but `/health` and `/metrics` requires; a request without it gets 401 (default: none, every route open)
//! - `FHIRPATH_TERMINOLOGY_MAX_CALLS`: Max remote terminology calls per ViewDefinition run: each
//!   distinct lookup, plus each identical lookup re-sent after a transient failure; a
//!   rate-limited answer (429, or 503 with `Retry-After`) is held, after the client's own
//!   back-off, until the server's retry time (default 1 s, at most 60 s); cache hits do not
//!   count (default: 1000; 0 disables)
//!
//! ## HTTP Compression
//!
//! Request bodies sent with `Content-Encoding: gzip` (or `deflate`, `br`,
//! `zstd`) are decompressed transparently before parsing; unsupported
//! encodings are rejected with `415 Unsupported Media Type`. Responses are
//! compressed when the client advertises support via `Accept-Encoding` —
//! except `application/parquet` and `application/zip` outputs, which are
//! already compressed and are returned as-is.
//!
//! ## CORS Configuration Examples
//!
//! ```bash
//! # Allow any origin (default)
//! sof-server --enable-cors true
//!
//! # Allow specific origins
//! sof-server --cors-origins "https://example.com,https://app.example.com"
//!
//! # Allow specific methods
//! sof-server --cors-methods "GET,POST,OPTIONS"
//!
//! # Allow specific headers
//! sof-server --cors-headers "Content-Type,Authorization,X-Requested-With"
//!
//! # Production configuration
//! SOF_ENABLE_CORS=true \
//! SOF_CORS_ORIGINS="https://app.example.com" \
//! SOF_CORS_METHODS="GET,POST,OPTIONS" \
//! SOF_CORS_HEADERS="Content-Type,Authorization" \
//! sof-server
//! ```

use helios_observability::redact::redact_url;
use helios_sof::app::{ServerConfig, create_app_with_config};
use std::net::SocketAddr;
use tracing::{info, warn};

/// Main server entry point
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Parse command line arguments first to get log level
    let config = parse_args();

    // Initialize observability: logging/tracing (+ optional OTLP), uptime, and
    // the Prometheus metrics recorder.
    helios_observability::uptime::init();
    helios_observability::telemetry::init("sof-server", &config.log_level);
    helios_observability::metrics::init("sof-server");

    // Propagate SOF_TERMINOLOGY_SERVER to FHIRPATH_TERMINOLOGY_SERVER so that any
    // FHIRPath evaluation (memberOf, subsumes, etc.) delegates terminology
    // operations to the configured HTS instance.
    if let Some(ref ts_url) = config.terminology_server {
        if std::env::var("FHIRPATH_TERMINOLOGY_SERVER").is_err() {
            // SAFETY: called before any threads are spawned by the tokio runtime.
            unsafe {
                std::env::set_var("FHIRPATH_TERMINOLOGY_SERVER", ts_url);
            }
            info!(
                url = %redact_url(ts_url),
                "SOF_TERMINOLOGY_SERVER wired to FHIRPath context"
            );
        }
    }

    info!("Starting SQL-on-FHIR server...");
    info!("Configuration: {}", config_for_log(&config));

    // Build the application router with configuration
    let app = create_app_with_config(&config);

    // Parse the host address
    let host: std::net::IpAddr = config.host.parse().unwrap_or_else(|_| {
        warn!("Invalid host address '{}', using 127.0.0.1", config.host);
        "127.0.0.1".parse().unwrap()
    });

    // Create the server address
    let addr = SocketAddr::from((host, config.port));
    info!("Server listening on {}", addr);
    if helios_observability::api_token::ApiToken::from_config(config.api_token.as_deref()).is_none()
    {
        helios_observability::exposure::warn_if_exposed(
            "sof-server",
            addr.ip(),
            "run views, read what SOF_SERVER_SOURCE_PREFIXES allows, and use the terminology server",
        );
    }
    if !helios_sof::app::allowed_hosts(&config).is_enforced()
        && config.allowed_hosts.trim().is_empty()
    {
        warn!(
            host = %config.host,
            "The Host header of requests is not checked on this bind address; \
             set SOF_ALLOWED_HOSTS to the names this server is reached by"
        );
    }

    // Create the server
    let listener = tokio::net::TcpListener::bind(addr).await?;

    // Start the server; drain on Ctrl-C or SIGTERM.
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let signal = helios_observability::shutdown::signal().await;
            info!(signal, "Shutdown signal received, draining connections");
        })
        .await?;
    // After the drain, so spans from the draining requests are exported too.
    helios_observability::telemetry::shutdown();

    Ok(())
}

/// The configuration for the startup log line. `ServerConfig`'s derived
/// `Debug` would print the terminology server URL whole, credentials included
/// (#2149), so the fields are listed here; destructuring without `..` makes a
/// new field a compile error until it is added.
fn config_for_log(config: &ServerConfig) -> String {
    let ServerConfig {
        port,
        host,
        log_level,
        max_body_size,
        request_timeout,
        enable_cors,
        cors_origins,
        cors_methods,
        cors_headers,
        terminology_server,
        source_prefixes,
        allowed_hosts,
        api_token,
    } = config;
    format!(
        "ServerConfig {{ port: {port}, host: {host:?}, log_level: {log_level:?}, \
         max_body_size: {max_body_size}, request_timeout: {request_timeout}, \
         enable_cors: {enable_cors}, cors_origins: {cors_origins:?}, \
         cors_methods: {cors_methods:?}, cors_headers: {cors_headers:?}, \
         terminology_server: {:?}, source_prefixes: {source_prefixes:?}, \
         allowed_hosts: {allowed_hosts:?}, api_token: {:?} }}",
        terminology_server.as_deref().map(redact_url),
        api_token.as_ref().map(|_| "<redacted>")
    )
}

/// Parse command line arguments for server configuration
fn parse_args() -> ServerConfig {
    use clap::Parser;

    #[derive(Parser, Debug)]
    #[command(
        author,
        version,
        about = "SQL-on-FHIR HTTP server",
        long_about = "HTTP server providing SQL-on-FHIR ViewDefinition transformation capabilities\n\nEnvironment variables:\n  SOF_SERVER_PORT - Server port (default: 8080)\n  SOF_SERVER_HOST - Server host (default: 127.0.0.1)\n  SOF_ALLOWED_HOSTS - Host names requests may be addressed to (comma-separated, * for any); empty checks only a loopback bind (default: empty)\n  SOF_LOG_LEVEL - Log level: error, warn, info, debug, trace (default: info)\n  SOF_MAX_BODY_SIZE - Maximum request body size in bytes (default: 10485760)\n  SOF_REQUEST_TIMEOUT - Request timeout in seconds (default: 30)\n  SOF_ENABLE_CORS - Enable CORS: true/false (default: true)\n  SOF_CORS_ORIGINS - Allowed origins (comma-separated, * for any) (default: *)\n  SOF_CORS_METHODS - Allowed methods (comma-separated, * for any) (default: GET,POST,PUT,DELETE,OPTIONS)\n  SOF_CORS_HEADERS - Allowed headers (comma-separated, * for any) (default: common headers)\n  SOF_SERVER_API_TOKEN - Bearer token every route but /health and /metrics requires (default: none, every route open)\n\nNote: When using wildcard (*) origins, credentials are disabled for security."
    )]
    struct Args {
        /// Port to bind the server to
        #[arg(short, long, env = "SOF_SERVER_PORT", default_value_t = 8080)]
        port: u16,

        /// Host address to bind to
        #[arg(
            short = 'H',
            long,
            env = "SOF_SERVER_HOST",
            default_value = "127.0.0.1"
        )]
        host: String,

        /// Host names requests may be addressed to (comma-separated, or * for
        /// any).
        ///
        /// A request whose `Host` header names another host is refused with 421,
        /// which is what stops a web page from reaching a loopback-only server
        /// through DNS rebinding. Ports are not compared. Left empty, the check
        /// applies only when `host` is a loopback address, and then allows the
        /// loopback names; any other bind is not checked. The loopback names
        /// stay allowed when names are listed.
        #[arg(long, env = "SOF_ALLOWED_HOSTS", default_value = "")]
        allowed_hosts: String,

        /// Log level (error, warn, info, debug, trace)
        #[arg(short, long, env = "SOF_LOG_LEVEL", default_value = "info")]
        log_level: String,

        /// Maximum request body size in bytes
        #[arg(
            short = 'm',
            long,
            env = "SOF_MAX_BODY_SIZE",
            default_value_t = 10_485_760
        )]
        max_body_size: usize,

        /// Request timeout in seconds
        #[arg(short = 't', long, env = "SOF_REQUEST_TIMEOUT", default_value_t = 30)]
        request_timeout: u64,

        /// Enable CORS
        #[arg(short = 'c', long, env = "SOF_ENABLE_CORS", default_value_t = true)]
        enable_cors: bool,

        /// Allowed CORS origins (comma-separated list, "*" for any)
        #[arg(long, env = "SOF_CORS_ORIGINS", default_value = "*")]
        cors_origins: String,

        /// Allowed CORS methods (comma-separated list, "*" for any)
        #[arg(
            long,
            env = "SOF_CORS_METHODS",
            default_value = "GET,POST,PUT,DELETE,OPTIONS"
        )]
        cors_methods: String,

        /// Allowed CORS headers (comma-separated list, "*" for any)
        #[arg(
            long,
            env = "SOF_CORS_HEADERS",
            default_value = "Accept,Accept-Language,Content-Type,Content-Language,Authorization,X-Requested-With,Content-Encoding"
        )]
        cors_headers: String,

        /// Terminology server URL for FHIRPath terminology functions (memberOf, subsumes, etc.)
        #[arg(long, env = "SOF_TERMINOLOGY_SERVER", hide_env_values = true)]
        terminology_server: Option<String>,

        /// URL prefixes a `$sql-run` `source` may name, comma-separated
        /// (`file:///srv/fhir/,https://data.example.org/exports/`). Unset,
        /// `source` is refused.
        #[arg(
            long,
            env = "SOF_SERVER_SOURCE_PREFIXES",
            hide_env_values = true,
            default_value = "",
            value_parser = helios_sof::data_source::SourcePolicy::parse
        )]
        source_prefixes: helios_sof::data_source::SourcePolicy,

        /// Largest `$sql-run` `source` loaded, in bytes; `0` is no limit. A
        /// source is read whole into memory.
        #[arg(
            long,
            env = "SOF_SERVER_SOURCE_MAX_BYTES",
            default_value_t = helios_sof::data_source::DEFAULT_SOURCE_MAX_BYTES
        )]
        source_max_bytes: u64,

        /// Shared bearer token every route but `/health` and `/metrics`
        /// requires. Unset or empty, every route is open.
        #[arg(long, env = "SOF_SERVER_API_TOKEN", hide_env_values = true)]
        api_token: Option<String>,
    }

    let args = Args::parse();

    ServerConfig {
        port: args.port,
        host: args.host,
        log_level: args.log_level,
        max_body_size: args.max_body_size,
        request_timeout: args.request_timeout,
        enable_cors: args.enable_cors,
        cors_origins: args.cors_origins,
        cors_methods: args.cors_methods,
        cors_headers: args.cors_headers,
        terminology_server: args.terminology_server,
        source_prefixes: args.source_prefixes.with_max_bytes(args.source_max_bytes),
        allowed_hosts: args.allowed_hosts,
        api_token: args.api_token,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_for_log_redacts_terminology_server_credentials() {
        let config = ServerConfig {
            terminology_server: Some(
                "https://user:PASSWORD@tx.example.org/r4?api_key=QUERYSECRET".to_string(),
            ),
            api_token: Some("TOKENSECRET".to_string()),
            ..ServerConfig::default()
        };
        let line = config_for_log(&config);
        assert!(!line.contains("TOKENSECRET"), "{line}");
        assert!(!line.contains("PASSWORD"), "{line}");
        assert!(!line.contains("QUERYSECRET"), "{line}");
        assert!(line.contains("tx.example.org/r4"), "{line}");
        assert!(line.contains("port: 8080"), "{line}");
    }
}

//! # FHIRPath Server Implementation
//!
//! This module provides an HTTP server for evaluating FHIRPath expressions
//! following the fhirpath-lab server API specification. The server accepts
//! FHIR Parameters resources and returns evaluation results suitable for
//! integration with fhirpath-lab and other tools.
//!
//! ## Features
//!
//! - **HTTP API**: Single POST endpoint for FHIRPath evaluation
//! - **Parse Debug Tree**: Generate AST visualizations for expressions
//! - **Variable Support**: Pass variables to expressions
//! - **Context Expressions**: Evaluate expressions with context
//! - **CORS Support**: Configurable cross-origin resource sharing
//! - **HTTP Compression**: Transparent request decompression and response compression
//! - **Health Check**: Basic health check endpoint
//!
//! ## API Endpoints
//!
//! ```text
//! POST /
//!   Body: FHIR Parameters resource with expression and resource
//!   Returns: FHIR Parameters resource with evaluation results
//!   Note: Auto-detects FHIR version from resource
//!
//! POST /r4 (if compiled with R4 feature)
//!   Body: FHIR Parameters resource with expression and R4 resource
//!   Returns: FHIR Parameters resource with evaluation results
//!
//! POST /r4b (if compiled with R4B feature)
//!   Body: FHIR Parameters resource with expression and R4B resource
//!   Returns: FHIR Parameters resource with evaluation results
//!
//! POST /r5 (if compiled with R5 feature)
//!   Body: FHIR Parameters resource with expression and R5 resource
//!   Returns: FHIR Parameters resource with evaluation results
//!
//! POST /r6 (if compiled with R6 feature)
//!   Body: FHIR Parameters resource with expression and R6 resource
//!   Returns: FHIR Parameters resource with evaluation results
//!
//! GET /health
//!   Returns: Health check status
//! ```
//!
//! ## Configuration
//!
//! The server supports configuration through both command-line arguments and
//! environment variables:
//!
//! - `FHIRPATH_SERVER_PORT` / `--port`: Server port (default: 3000)
//! - `FHIRPATH_SERVER_HOST` / `--host`: Server host (default: 127.0.0.1)
//! - `FHIRPATH_ALLOWED_HOSTS` / `--allowed-hosts`: Host names requests may be
//!   addressed to, comma-separated, `*` for any; a request whose `Host` names
//!   another host gets 421. Empty (default): only the loopback names on a
//!   loopback bind, no check on any other bind. More than one `Host` header
//!   gets 400, whatever this is set to
//! - `FHIRPATH_LOG_LEVEL` / `--log-level`: Log level (default: info)
//! - `FHIRPATH_ENABLE_CORS` / `--enable-cors`: Enable CORS (default: true)
//! - `FHIRPATH_CORS_ORIGINS` / `--cors-origins`: Allowed origins (default: *)
//! - `FHIRPATH_MAX_BODY_SIZE` / `--max-body-size`: Max request body size in
//!   bytes, measured after decompression (default: 10485760)
//! - `FHIRPATH_TERMINOLOGY_TIMEOUT`: Terminology request timeout in seconds,
//!   `0` to disable (default: 30)
//! - `FHIRPATH_TERMINOLOGY_MAX_RESPONSE_BYTES`: Largest terminology response body
//!   read, in bytes after decompression, `0` to disable (default: 67108864)
//! - `FHIRPATH_TERMINOLOGY_MAX_CALLS`: Max remote terminology server calls per
//!   evaluation: each distinct lookup, plus each identical lookup re-sent after a
//!   transient failure; a rate-limited answer (429, or 503 with `Retry-After`) is held,
//!   after the client's own back-off, until the server's retry time (default 1 s, at
//!   most 60 s); cache hits do not count. `0` to disable (default: 1000)
//! - `FHIRPATH_SERVER_API_TOKEN` / `--api-token`: Bearer token every route but
//!   `/health` and `/metrics` requires; a request without it gets 401
//!   (default: none, every route open)
//!
//! ## HTTP Compression
//!
//! Request bodies sent with `Content-Encoding: gzip` (or `deflate`, `br`,
//! `zstd`) are decompressed transparently before parsing; unsupported
//! encodings are rejected with `415 Unsupported Media Type`. Responses are
//! compressed when the client advertises support via `Accept-Encoding`, with
//! `Content-Encoding` and `Vary: Accept-Encoding` set accordingly. Because the
//! body-size limit is enforced on the decompressed body, a small
//! highly-compressed payload cannot bypass `FHIRPATH_MAX_BODY_SIZE`.
//!
//! ## Usage Example
//!
//! ```bash
//! # Start server with defaults
//! fhirpath-server
//!
//! # Custom configuration
//! fhirpath-server --port 8080 --host 0.0.0.0
//!
//! # Test the server
//! curl -X POST http://localhost:3000 \
//!   -H "Content-Type: application/json" \
//!   -d @request.json
//! ```

use axum::{
    Router,
    extract::DefaultBodyLimit,
    routing::{get, post},
};
use clap::Parser;
use helios_observability::allowed_hosts::{AllowedHosts, Refusal};
use helios_observability::api_token::{self, ApiToken};
use helios_observability::redact::redact_url;
use http::{HeaderValue, Method};
use std::net::SocketAddr;
use tower_http::compression::CompressionLayer;
use tower_http::cors::CorsLayer;
use tower_http::decompression::RequestDecompressionLayer;
use tower_http::trace::TraceLayer;
use tracing::{info, warn};

/// Default maximum request body size in bytes (10 MiB), measured after
/// decompression. Mirrors `HFS_MAX_BODY_SIZE` / `SOF_MAX_BODY_SIZE` /
/// `HTS_MAX_BODY_SIZE`.
const DEFAULT_MAX_BODY_SIZE: usize = 10 * 1024 * 1024;

use crate::handlers::{evaluate_fhirpath, health_check};

/// Server configuration
///
/// `Debug` redacts the terminology server URL's credentials, query and
/// fragment: the server logs this struct at startup.
#[derive(Clone)]
pub struct ServerConfig {
    /// Port to bind the server to
    pub port: u16,
    /// Host address to bind to
    pub host: String,
    /// Log level for the server
    pub log_level: String,
    /// Whether to enable CORS
    pub enable_cors: bool,
    /// Allowed CORS origins (comma-separated list, "*" for any)
    pub cors_origins: String,
    /// Allowed CORS methods (comma-separated list, "*" for any)
    pub cors_methods: String,
    /// Allowed CORS headers (comma-separated list, "*" for any)
    pub cors_headers: String,
    /// Maximum request body size in bytes, measured after decompression
    pub max_body_size: usize,
    /// Terminology server URL (defaults based on FHIR version)
    pub terminology_server: Option<String>,
    /// Further terminology servers a request's `terminologyServer` may name;
    /// `terminology_server` is always allowed.
    pub allowed_terminology_servers: Vec<String>,
    /// Host names requests may be addressed to (comma-separated list, "*" for
    /// any). Empty: only the loopback names on a loopback bind, no check on
    /// any other bind.
    pub allowed_hosts: String,
    /// Shared bearer token every route but `/health` and `/metrics` requires
    /// (#3144). `None` or blank leaves every route open.
    pub api_token: Option<String>,
}

impl std::fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            port,
            host,
            log_level,
            enable_cors,
            cors_origins,
            cors_methods,
            cors_headers,
            max_body_size,
            terminology_server,
            allowed_terminology_servers,
            allowed_hosts,
            api_token,
        } = self;
        f.debug_struct("ServerConfig")
            .field("port", port)
            .field("host", host)
            .field("log_level", log_level)
            .field("enable_cors", enable_cors)
            .field("cors_origins", cors_origins)
            .field("cors_methods", cors_methods)
            .field("cors_headers", cors_headers)
            .field("max_body_size", max_body_size)
            .field(
                "terminology_server",
                &terminology_server.as_deref().map(redact_url),
            )
            .field(
                "allowed_terminology_servers",
                &allowed_terminology_servers
                    .iter()
                    .map(|url| redact_url(url))
                    .collect::<Vec<_>>(),
            )
            .field("allowed_hosts", allowed_hosts)
            .field("api_token", &api_token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            port: 3000,
            host: "127.0.0.1".to_string(),
            log_level: "info".to_string(),
            enable_cors: true,
            cors_origins: "*".to_string(),
            cors_methods: "GET,POST,OPTIONS".to_string(),
            cors_headers:
                "Accept,Accept-Language,Content-Type,Content-Language,Authorization,Content-Encoding"
                    .to_string(),
            max_body_size: DEFAULT_MAX_BODY_SIZE,
            terminology_server: None,
            allowed_terminology_servers: Vec::new(),
            allowed_hosts: String::new(),
            api_token: None,
        }
    }
}

/// Command-line arguments for the server
#[derive(Parser, Debug)]
#[command(
    author,
    version,
    about = "FHIRPath HTTP server",
    long_about = "HTTP server providing FHIRPath expression evaluation for fhirpath-lab integration\n\nEnvironment variables:\n  FHIRPATH_SERVER_PORT - Server port (default: 3000)\n  FHIRPATH_SERVER_HOST - Server host (default: 127.0.0.1)\n  FHIRPATH_ALLOWED_HOSTS - Host names requests may be addressed to (comma-separated, * for any); empty checks only a loopback bind (default: empty)\n  FHIRPATH_LOG_LEVEL - Log level: error, warn, info, debug, trace (default: info)\n  FHIRPATH_ENABLE_CORS - Enable CORS: true/false (default: true)\n  FHIRPATH_CORS_ORIGINS - Allowed origins (comma-separated, * for any) (default: *)\n  FHIRPATH_CORS_METHODS - Allowed methods (comma-separated, * for any) (default: GET,POST,OPTIONS)\n  FHIRPATH_CORS_HEADERS - Allowed headers (comma-separated, * for any) (default: common headers)\n  FHIRPATH_MAX_BODY_SIZE - Max request body size in bytes, measured after decompression (default: 10485760)\n  FHIRPATH_TERMINOLOGY_SERVER - Terminology server base URL (no default; required for %terminologies and memberOf)\n  FHIRPATH_SERVER_ALLOWED_TERMINOLOGY_SERVERS - Further terminology servers a request's terminologyServer parameter may name, comma-separated (default: none)\n  FHIRPATH_TERMINOLOGY_TIMEOUT - Terminology request timeout in seconds, 0 to disable (default: 30)\n  FHIRPATH_TERMINOLOGY_MAX_RESPONSE_BYTES - Largest terminology response body read, in bytes, 0 to disable (default: 67108864)\n  FHIRPATH_TERMINOLOGY_MAX_CALLS - Max remote terminology server calls per evaluation (each distinct lookup, plus each identical lookup re-sent after a transient failure; a rate-limited answer (429, or 503 with Retry-After) is held, after the client's own back-off, until the server's retry time (default 1 s, at most 60 s); cache hits do not count), 0 to disable (default: 1000)\n  FHIRPATH_SERVER_API_TOKEN - Bearer token every route but /health and /metrics requires (default: none, every route open)"
)]
pub struct ServerArgs {
    /// Port to bind the server to
    #[arg(short, long, env = "FHIRPATH_SERVER_PORT", default_value_t = 3000)]
    pub port: u16,

    /// Host address to bind to
    #[arg(
        short = 'H',
        long,
        env = "FHIRPATH_SERVER_HOST",
        default_value = "127.0.0.1"
    )]
    pub host: String,

    /// Host names requests may be addressed to (comma-separated, or * for
    /// any).
    ///
    /// A request whose `Host` header names another host is refused with 421,
    /// which is what stops a web page from reaching a loopback-only server
    /// through DNS rebinding. Ports are not compared. Left empty, the check
    /// applies only when `host` is a loopback address, and then allows the
    /// loopback names; any other bind is not checked. The loopback names
    /// stay allowed when names are listed.
    #[arg(long, env = "FHIRPATH_ALLOWED_HOSTS", default_value = "")]
    pub allowed_hosts: String,

    /// Log level (error, warn, info, debug, trace)
    #[arg(short, long, env = "FHIRPATH_LOG_LEVEL", default_value = "info")]
    pub log_level: String,

    /// Enable CORS
    #[arg(
        short = 'c',
        long,
        env = "FHIRPATH_ENABLE_CORS",
        default_value_t = true
    )]
    pub enable_cors: bool,

    /// Allowed CORS origins (comma-separated list, "*" for any)
    #[arg(long, env = "FHIRPATH_CORS_ORIGINS", default_value = "*")]
    pub cors_origins: String,

    /// Allowed CORS methods (comma-separated list, "*" for any)
    #[arg(
        long,
        env = "FHIRPATH_CORS_METHODS",
        default_value = "GET,POST,OPTIONS"
    )]
    pub cors_methods: String,

    /// Allowed CORS headers (comma-separated list, "*" for any)
    #[arg(
        long,
        env = "FHIRPATH_CORS_HEADERS",
        default_value = "Accept,Accept-Language,Content-Type,Content-Language,Authorization,Content-Encoding"
    )]
    pub cors_headers: String,

    /// Maximum request body size in bytes, measured after decompression
    #[arg(
        long,
        env = "FHIRPATH_MAX_BODY_SIZE",
        default_value_t = DEFAULT_MAX_BODY_SIZE
    )]
    pub max_body_size: usize,

    /// Terminology server URL (defaults based on FHIR version)
    #[arg(long, env = "FHIRPATH_TERMINOLOGY_SERVER", hide_env_values = true)]
    pub terminology_server: Option<String>,

    /// Further terminology servers a request's `terminologyServer` parameter
    /// may name, comma-separated. Unset, a request may name only
    /// FHIRPATH_TERMINOLOGY_SERVER.
    #[arg(
        long,
        env = "FHIRPATH_SERVER_ALLOWED_TERMINOLOGY_SERVERS",
        hide_env_values = true,
        value_delimiter = ','
    )]
    pub allowed_terminology_servers: Vec<String>,

    /// Shared bearer token every route but `/health` and `/metrics`
    /// requires. Unset or empty, every route is open.
    #[arg(long, env = "FHIRPATH_SERVER_API_TOKEN", hide_env_values = true)]
    pub api_token: Option<String>,
}

impl From<ServerArgs> for ServerConfig {
    fn from(args: ServerArgs) -> Self {
        ServerConfig {
            port: args.port,
            host: args.host,
            log_level: args.log_level,
            enable_cors: args.enable_cors,
            cors_origins: args.cors_origins,
            cors_methods: args.cors_methods,
            cors_headers: args.cors_headers,
            max_body_size: args.max_body_size,
            terminology_server: args.terminology_server,
            allowed_terminology_servers: args.allowed_terminology_servers,
            allowed_hosts: args.allowed_hosts,
            api_token: args.api_token,
        }
    }
}

/// Run the FHIRPath server
pub async fn run_server(config: ServerConfig) -> Result<(), Box<dyn std::error::Error>> {
    // Initialize observability: logging/tracing (+ optional OTLP), uptime, and
    // the Prometheus metrics recorder.
    helios_observability::uptime::init();
    helios_observability::telemetry::init("fhirpath-server", &config.log_level);
    helios_observability::metrics::init("fhirpath-server");

    info!("Starting FHIRPath server...");
    info!("Configuration: {:?}", config);

    // Build the application
    let app = create_app(&config);

    // Parse the host address
    let host: std::net::IpAddr = config.host.parse().unwrap_or_else(|_| {
        warn!("Invalid host address '{}', using 127.0.0.1", config.host);
        "127.0.0.1".parse().unwrap()
    });

    // Create the server address
    let addr = SocketAddr::from((host, config.port));
    info!("Server listening on {}", addr);
    if ApiToken::from_config(config.api_token.as_deref()).is_none() {
        helios_observability::exposure::warn_if_exposed(
            "fhirpath-server",
            addr.ip(),
            "evaluate expressions and use the terminology server",
        );
    }
    if !allowed_hosts(&config).is_enforced() && config.allowed_hosts.trim().is_empty() {
        warn!(
            host = %config.host,
            "The Host header of requests is not checked on this bind address; \
             set FHIRPATH_ALLOWED_HOSTS to the names this server is reached by"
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

/// Create the axum application with all routes
pub fn create_app(config: &ServerConfig) -> Router {
    let mut app = Router::new()
        // Main evaluation endpoint (auto-detects version)
        .route("/", post(evaluate_fhirpath))
        // Health check endpoint
        .route("/health", get(health_check));

    // Add version-specific endpoints based on enabled features
    #[cfg(feature = "R4")]
    {
        app = app.route("/r4", post(crate::handlers::evaluate_fhirpath_r4));
    }

    #[cfg(feature = "R4B")]
    {
        app = app.route("/r4b", post(crate::handlers::evaluate_fhirpath_r4b));
    }

    #[cfg(feature = "R5")]
    {
        app = app.route("/r5", post(crate::handlers::evaluate_fhirpath_r5));
    }

    #[cfg(feature = "R6")]
    {
        app = app.route("/r6", post(crate::handlers::evaluate_fhirpath_r6));
    }

    app = app.layer(axum::Extension(std::sync::Arc::new(
        crate::handlers::TerminologyServerPolicy::new(
            config.terminology_server.as_deref(),
            &config.allowed_terminology_servers,
        ),
    )));

    // Transparently decompress request bodies sent with `Content-Encoding`
    // (gzip, deflate, br, zstd) and compress responses when the client sends
    // `Accept-Encoding`. Unsupported request encodings get 415. Because the
    // decompression layer replaces the request body before any extractor or
    // handler reads it, the body-size limit below applies to the
    // *decompressed* bytes — a small highly-compressed payload cannot bypass
    // `FHIRPATH_MAX_BODY_SIZE`. Kept inside the CORS layer so 415/413 error
    // responses still carry CORS headers for browser clients.
    app = app
        .layer(RequestDecompressionLayer::new())
        .layer(CompressionLayer::new());

    // `FHIRPATH_SERVER_API_TOKEN`: every route but `/health` needs the bearer
    // token. Inside CORS, so preflights are answered and a 401 carries CORS
    // headers; `/metrics` is merged below, outside it.
    if let Some(token) = ApiToken::from_config(config.api_token.as_deref()) {
        app = app.layer(axum::middleware::from_fn(move |request, next| {
            api_token::require(token.clone(), &["/health"], request, next)
        }));
    }

    // A panic in a handler is answered with 500 and an OperationOutcome
    // instead of a closed connection; the layers below see that 500.
    app = app.layer(axum::middleware::from_fn(
        helios_observability::panics::catch_panic,
    ));

    // Add CORS if enabled
    if config.enable_cors {
        app = app.layer(build_cors_layer(config));
    }

    // Raise the body-size limit from axum's 2 MiB default to the configured
    // ceiling so `FHIRPATH_MAX_BODY_SIZE` / `--max-body-size` actually takes
    // effect. Without this, axum's `DefaultBodyLimit` extractor rejects any
    // request > 2 MiB with 413 before the handler runs. Mirrors the pattern
    // used in `crates/rest/src/lib.rs` and `crates/sof/src/server.rs`.
    app = app.layer(DefaultBodyLimit::max(config.max_body_size));

    // Add tracing: method and path only, the default span logs the query
    // string (#2149).
    app = app.layer(
        TraceLayer::new_for_http().make_span_with(helios_observability::middleware::request_span),
    );

    // Observability: `/metrics` (state-free).
    app = app.merge(helios_observability::metrics::router());

    // Refuse a request addressed to a host this server does not answer to,
    // or with more than one `Host` header, on every route, `/health` and
    // `/metrics` included.
    app = helios_observability::allowed_hosts::guard(app, allowed_hosts(config), host_refusal);

    // Per-request metrics and trace span, around the check so that a refused
    // request is counted too.
    app.layer(axum::middleware::from_fn(
        helios_observability::middleware::track,
    ))
}

/// The allow-list `FHIRPATH_ALLOWED_HOSTS` and `FHIRPATH_SERVER_HOST` describe.
///
/// A host that is not an IP address counts as `127.0.0.1`, which is what
/// [`run_server`] binds in that case.
pub fn allowed_hosts(config: &ServerConfig) -> AllowedHosts {
    let bind_host = match config.host.parse::<std::net::IpAddr>() {
        Ok(_) => config.host.as_str(),
        Err(_) => "127.0.0.1",
    };
    AllowedHosts::new(bind_host, &config.allowed_hosts, None)
}

/// The `400` answered to a request with more than one `Host` header, or the
/// `421` answered to one addressed to a host outside the allow-list.
fn host_refusal(reason: Refusal) -> axum::response::Response {
    use axum::response::IntoResponse;

    let (code, diagnostics) = match reason {
        Refusal::DuplicateHost => ("invalid", "the request carries more than one Host header"),
        Refusal::UnknownHost => (
            "forbidden",
            "the request names a host this server does not answer to; list the host in FHIRPATH_ALLOWED_HOSTS to allow it",
        ),
    };
    let operation_outcome = serde_json::json!({
        "resourceType": "OperationOutcome",
        "issue": [{
            "severity": "error",
            "code": code,
            "diagnostics": diagnostics
        }]
    });
    (reason.status(), axum::Json(operation_outcome)).into_response()
}

/// Build CORS layer from configuration
fn build_cors_layer(config: &ServerConfig) -> CorsLayer {
    use tower_http::cors::{AllowHeaders, AllowMethods, AllowOrigin};

    let mut cors = CorsLayer::new();

    // Check if we're using wildcards
    let using_wildcard_origin = config.cors_origins == "*";
    let using_wildcard_methods = config.cors_methods == "*";
    let using_wildcard_headers = config.cors_headers == "*";
    let using_any_wildcard =
        using_wildcard_origin || using_wildcard_methods || using_wildcard_headers;

    // Configure origins
    if using_wildcard_origin {
        cors = cors.allow_origin(AllowOrigin::any());
    } else {
        let origins: Vec<HeaderValue> = config
            .cors_origins
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .filter_map(|s| HeaderValue::from_str(s).ok())
            .collect();
        cors = cors.allow_origin(origins);
    }

    // Configure methods
    if using_wildcard_methods {
        cors = cors.allow_methods(AllowMethods::any());
    } else {
        let methods: Vec<Method> = config
            .cors_methods
            .split(',')
            .map(|s| s.trim().to_uppercase())
            .filter(|s| !s.is_empty())
            .filter_map(|s| Method::from_bytes(s.as_bytes()).ok())
            .collect();
        cors = cors.allow_methods(methods);
    }

    // Configure headers
    if using_wildcard_headers {
        cors = cors.allow_headers(AllowHeaders::any());
    } else {
        let headers: Vec<http::HeaderName> = config
            .cors_headers
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.parse().ok())
            .collect();
        cors = cors.allow_headers(headers);
    }

    // Only allow credentials if not using wildcards
    if !using_any_wildcard {
        cors = cors.allow_credentials(true);
    } else {
        info!("CORS: Using wildcards, credentials are disabled for security");
    }

    cors
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::json;
    use tower::ServiceExt; // for oneshot

    #[test]
    fn config_debug_redacts_terminology_server_credentials() {
        let config = ServerConfig {
            terminology_server: Some(
                "https://user:PASSWORD@tx.example.org/r4?api_key=QUERYSECRET".to_string(),
            ),
            api_token: Some("TOKENSECRET".to_string()),
            ..ServerConfig::default()
        };
        let debug = format!("{config:?}");
        assert!(!debug.contains("TOKENSECRET"), "{debug}");
        assert!(!debug.contains("PASSWORD"), "{debug}");
        assert!(!debug.contains("QUERYSECRET"), "{debug}");
        assert!(debug.contains("tx.example.org/r4"), "{debug}");
        assert!(debug.contains("port: 3000"), "{debug}");
    }

    #[tokio::test]
    async fn test_health_check() {
        let config = ServerConfig::default();
        let app = create_app(&config);

        // Create a request to the health endpoint
        let request = Request::builder()
            .uri("/health")
            .body(Body::empty())
            .unwrap();

        // Send the request and get the response
        let response = app.oneshot(request).await.unwrap();

        // Check the status code
        assert_eq!(response.status(), StatusCode::OK);

        // Check the response body
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["status"], "ok");
        assert_eq!(json["service"], "fhirpath-server");
        assert_eq!(json["version"], env!("CARGO_PKG_VERSION"));
    }

    #[tokio::test]
    async fn test_create_app_with_cors() {
        let mut config = ServerConfig::default();
        config.enable_cors = true;
        config.cors_origins = "http://localhost:3000".to_string();

        let app = create_app(&config);

        // Test that the app can be created with CORS configuration
        let request = Request::builder()
            .method("OPTIONS")
            .uri("/")
            .header("Origin", "http://localhost:3000")
            .body(Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();

        // CORS preflight should return OK
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[test]
    fn test_server_config_default() {
        let config = ServerConfig::default();
        assert_eq!(config.port, 3000);
        assert_eq!(config.host, "127.0.0.1");
        assert_eq!(config.log_level, "info");
        assert!(config.enable_cors);
        assert_eq!(config.cors_origins, "*");
        assert_eq!(config.cors_methods, "GET,POST,OPTIONS");
        assert_eq!(
            config.cors_headers,
            "Accept,Accept-Language,Content-Type,Content-Language,Authorization,Content-Encoding"
        );
        assert_eq!(config.max_body_size, 10 * 1024 * 1024);
    }

    #[test]
    fn test_server_args_to_config() {
        let args = ServerArgs {
            port: 8080,
            host: "0.0.0.0".to_string(),
            log_level: "debug".to_string(),
            enable_cors: false,
            cors_origins: "http://example.com".to_string(),
            cors_methods: "GET,POST".to_string(),
            cors_headers: "Content-Type".to_string(),
            max_body_size: 2048,
            terminology_server: None,
            allowed_terminology_servers: Vec::new(),
            allowed_hosts: "fhirpath.example".to_string(),
            api_token: None,
        };

        let config: ServerConfig = args.into();
        assert_eq!(config.port, 8080);
        assert_eq!(config.host, "0.0.0.0");
        assert_eq!(config.log_level, "debug");
        assert!(!config.enable_cors);
        assert_eq!(config.cors_origins, "http://example.com");
        assert_eq!(config.cors_methods, "GET,POST");
        assert_eq!(config.cors_headers, "Content-Type");
        assert_eq!(config.max_body_size, 2048);
        assert_eq!(config.allowed_hosts, "fhirpath.example");
    }

    #[tokio::test]
    async fn test_cors_wildcard_configuration() {
        let mut config = ServerConfig::default();
        config.enable_cors = true;
        config.cors_origins = "*".to_string();
        config.cors_methods = "*".to_string();
        config.cors_headers = "*".to_string();

        let app = create_app(&config);

        // Test with any origin
        let request = Request::builder()
            .method("OPTIONS")
            .uri("/")
            .header("Origin", "http://any-origin.com")
            .body(Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_cors_specific_origins() {
        let mut config = ServerConfig::default();
        config.enable_cors = true;
        config.cors_origins = "http://localhost:3000,http://localhost:4000".to_string();

        let app = create_app(&config);

        // Test with allowed origin
        let request = Request::builder()
            .method("OPTIONS")
            .uri("/")
            .header("Origin", "http://localhost:3000")
            .body(Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_cors_disabled() {
        let mut config = ServerConfig::default();
        config.enable_cors = false;

        let app = create_app(&config);

        // Without CORS, OPTIONS request should still work but without CORS headers
        let request = Request::builder()
            .method("OPTIONS")
            .uri("/")
            .header("Origin", "http://localhost:3000")
            .body(Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();
        // The response status depends on route handling, but it should not crash
        assert!(
            response.status() == StatusCode::OK
                || response.status() == StatusCode::METHOD_NOT_ALLOWED
        );
    }

    #[tokio::test]
    async fn test_post_endpoint_exists() {
        let config = ServerConfig::default();
        let app = create_app(&config);

        // Create a minimal Parameters resource for testing
        let parameters = json!({
            "resourceType": "Parameters",
            "parameter": []
        });

        let request = Request::builder()
            .method("POST")
            .uri("/")
            .header("Content-Type", "application/json")
            .body(Body::from(parameters.to_string()))
            .unwrap();

        let response = app.oneshot(request).await.unwrap();
        // We expect it to process the request (might fail due to missing parameters, but endpoint exists)
        assert!(
            response.status() == StatusCode::OK || response.status() == StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn test_build_cors_layer_with_empty_values() {
        let mut config = ServerConfig::default();
        config.cors_origins = "".to_string();
        config.cors_methods = "".to_string();
        config.cors_headers = "".to_string();

        // Should not panic
        let _cors_layer = build_cors_layer(&config);
    }

    #[test]
    fn test_build_cors_layer_with_mixed_values() {
        let mut config = ServerConfig::default();
        config.cors_origins = "http://localhost:3000,http://localhost:4000".to_string();
        config.cors_methods = "GET,POST,PUT".to_string();
        config.cors_headers = "*".to_string();

        // Should not panic and handle mixed wildcard/specific values
        let _cors_layer = build_cors_layer(&config);
    }

    #[test]
    fn test_build_cors_layer_credentials_logic() {
        // Test that credentials are disabled when using wildcards
        let mut config = ServerConfig::default();
        config.cors_origins = "*".to_string();
        let _cors_layer = build_cors_layer(&config);
        // No direct way to test this without inspecting the layer internals
        // but the code should execute without panic

        // Test that credentials can be enabled with specific origins
        config.cors_origins = "http://localhost:3000".to_string();
        config.cors_methods = "GET,POST".to_string();
        config.cors_headers = "Content-Type".to_string();
        let _cors_layer = build_cors_layer(&config);
    }

    #[tokio::test]
    async fn test_invalid_host_address_handling() {
        // The run_server function handles invalid host addresses
        // We can't easily test run_server directly, but we can test
        // that the server creation doesn't panic with various configs
        let mut config = ServerConfig::default();
        config.host = "invalid-host-@#$".to_string();

        // This would normally be handled in run_server with a fallback to 127.0.0.1
        // Just verify the app can be created
        let _app = create_app(&config);
    }

    #[cfg(feature = "R4")]
    #[tokio::test]
    async fn test_r4_endpoint_exists() {
        let config = ServerConfig::default();
        let app = create_app(&config);

        // Create a minimal Parameters resource for testing
        let parameters = json!({
            "resourceType": "Parameters",
            "parameter": []
        });

        let request = Request::builder()
            .method("POST")
            .uri("/r4")
            .header("Content-Type", "application/json")
            .body(Body::from(parameters.to_string()))
            .unwrap();

        let response = app.oneshot(request).await.unwrap();
        // We expect it to process the request (might fail due to missing parameters, but endpoint exists)
        assert!(
            response.status() == StatusCode::OK || response.status() == StatusCode::BAD_REQUEST
        );
    }

    #[cfg(feature = "R4B")]
    #[tokio::test]
    async fn test_r4b_endpoint_exists() {
        let config = ServerConfig::default();
        let app = create_app(&config);

        let parameters = json!({
            "resourceType": "Parameters",
            "parameter": []
        });

        let request = Request::builder()
            .method("POST")
            .uri("/r4b")
            .header("Content-Type", "application/json")
            .body(Body::from(parameters.to_string()))
            .unwrap();

        let response = app.oneshot(request).await.unwrap();
        assert!(
            response.status() == StatusCode::OK || response.status() == StatusCode::BAD_REQUEST
        );
    }

    #[cfg(feature = "R5")]
    #[tokio::test]
    async fn test_r5_endpoint_exists() {
        let config = ServerConfig::default();
        let app = create_app(&config);

        let parameters = json!({
            "resourceType": "Parameters",
            "parameter": []
        });

        let request = Request::builder()
            .method("POST")
            .uri("/r5")
            .header("Content-Type", "application/json")
            .body(Body::from(parameters.to_string()))
            .unwrap();

        let response = app.oneshot(request).await.unwrap();
        assert!(
            response.status() == StatusCode::OK || response.status() == StatusCode::BAD_REQUEST
        );
    }

    #[cfg(feature = "R6")]
    #[tokio::test]
    async fn test_r6_endpoint_exists() {
        let config = ServerConfig::default();
        let app = create_app(&config);

        let parameters = json!({
            "resourceType": "Parameters",
            "parameter": []
        });

        let request = Request::builder()
            .method("POST")
            .uri("/r6")
            .header("Content-Type", "application/json")
            .body(Body::from(parameters.to_string()))
            .unwrap();

        let response = app.oneshot(request).await.unwrap();
        assert!(
            response.status() == StatusCode::OK || response.status() == StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn test_version_endpoints_conditional_compilation() {
        // Test that endpoints are only available when features are enabled
        let config = ServerConfig::default();
        let _app = create_app(&config);

        // Test R4 endpoint
        #[cfg(not(feature = "R4"))]
        {
            let request = Request::builder()
                .method("POST")
                .uri("/r4")
                .body(Body::empty())
                .unwrap();
            let response = _app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }

        // Test R4B endpoint
        #[cfg(not(feature = "R4B"))]
        {
            let request = Request::builder()
                .method("POST")
                .uri("/r4b")
                .body(Body::empty())
                .unwrap();
            let response = _app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }

        // Test R5 endpoint
        #[cfg(not(feature = "R5"))]
        {
            let request = Request::builder()
                .method("POST")
                .uri("/r5")
                .body(Body::empty())
                .unwrap();
            let response = _app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }

        // Test R6 endpoint
        #[cfg(not(feature = "R6"))]
        {
            let request = Request::builder()
                .method("POST")
                .uri("/r6")
                .body(Body::empty())
                .unwrap();
            let response = _app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
    }
}

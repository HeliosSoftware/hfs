//! Shared observability wiring for Helios servers.
//!
//! This crate centralizes the telemetry surface so the four Helios server
//! binaries (`hfs`, `hts`, `sof-server`, `fhirpath-server`) expose a uniform
//! set of endpoints and signals without duplicating wiring:
//!
//! - [`uptime`] — process start-time tracking, surfaced on `/health` and as the
//!   `uptime_seconds` metric.
//! - [`metrics`] — global Prometheus recorder + a `GET /metrics` router.
//! - [`middleware`] — per-request count/latency metrics and a tracing span.
//! - [`telemetry`] — `tracing-subscriber` init, optionally bridged to OTLP
//!   (feature `otel`).
//! - [`dashboard`] — process-global provider of storage-count snapshots for the
//!   web UI's "FHIR resources over time" chart, registered by the server.
//! - [`dashboard_counters`] — process-local per-tenant, per-type live resource
//!   counters fed by the server's post-commit write observer and reconciled
//!   from storage, so the chart stays readable while storage aggregates are too
//!   slow (#1078). The server owns and injects the instance; there is no global.
//! - [`dashboard_metrics`] — process-level Prometheus metrics for the
//!   dashboard's background counter reconcile (pass timing, storage query
//!   latency and errors, seed queue depth, corrections). No tenant or
//!   resource-type labels.
//! - [`composite_metrics`] — process-level Prometheus metrics for composite
//!   storage's secondary sync: final failures by backend and operation, and
//!   the number of resources recorded as needing a reindex (#1334).
//! - [`deferred_index_metrics`] — process-level Prometheus metrics for MongoDB's
//!   deferred search indexing of large transaction Bundles: the ledger backlog
//!   and the age of its oldest document (as the latest repair pass left them),
//!   failed repair documents, and each post-commit step's duration, rows and
//!   incomplete outcomes (#2034, #2036). Only a fixed `reason` label.
//! - [`pool_metrics`] — process-level Prometheus gauges for the server's
//!   PostgreSQL connection pools (ceiling, open, idle, waiting callers),
//!   sampled at scrape time from sources the server registers (#1907). Only
//!   a fixed `pool` label.
//! - [`allowed_hosts`] — refuses, with `421`, a request whose `Host` names a
//!   host the server does not answer to; in force by default on a loopback
//!   bind, where it stops DNS rebinding (#3629). Refuses, with `400`, a
//!   request with more than one `Host` header (#3819).
//! - [`exposure`] — startup warning for a server that authenticates no caller
//!   and is bound to an address other hosts can reach.
//! - [`api_token`] — optional shared bearer token a standalone server can
//!   require of every caller (#3144).
//! - [`background`] — panic containment for periodic background loops: a
//!   panicking iteration is logged and counted in
//!   `hfs_background_task_panics_total{task}` and the loop continues (#3065).
//! - [`auth_metrics`] — a counter of authenticated requests served from the
//!   default tenant because the token carried no tenant claim (#2704). No
//!   labels.
//! - [`panics`] — answers a request whose handler panicked with `500` and an
//!   OperationOutcome instead of a closed connection, and logs it (#3145).
//! - [`shutdown`] — the SIGINT/SIGTERM future every server drains on.
//! - [`egress`] — which addresses a request to a caller-chosen destination must
//!   not reach.
//! - [`redact`] — strips credentials from URLs before they reach logs or
//!   responses (#2149).
//!
//! ## Typical wiring
//!
//! ```rust,ignore
//! // in main(), before serving:
//! helios_observability::uptime::init();
//! helios_observability::telemetry::init("hfs", &log_level);
//! helios_observability::metrics::init("hfs");
//!
//! let app = my_router()
//!     .merge(helios_observability::metrics::router())
//!     .layer(axum::middleware::from_fn(helios_observability::middleware::track));
//!
//! axum::serve(listener, app)
//!     .with_graceful_shutdown(async {
//!         helios_observability::shutdown::signal().await;
//!     })
//!     .await?;
//! // after the drain, not inside the shutdown future:
//! helios_observability::telemetry::shutdown();
//! ```
//!
//! ## Design notes
//!
//! - `/metrics` uses the maintained `metrics` + `metrics-exporter-prometheus`
//!   stack, not `opentelemetry-prometheus` (unmaintained, RUSTSEC advisory).
//! - OTLP *metrics* are expected to be produced by an OpenTelemetry Collector
//!   scraping `/metrics`; the app itself only pushes OTLP *traces*.

pub mod allowed_hosts;
pub mod api_token;
pub mod auth_metrics;
pub mod background;
pub mod bootstrap_metrics;
pub mod composite_metrics;
pub mod dashboard;
pub mod dashboard_counters;
pub mod dashboard_metrics;
pub mod deferred_index_metrics;
pub mod egress;
pub mod exposure;
pub mod metrics;
pub mod middleware;
pub mod mode;
pub mod panics;
pub mod pool_metrics;
pub mod redact;
pub mod reqlog;
pub mod shutdown;
pub mod subscriptions;
pub mod telemetry;
pub mod uptime;

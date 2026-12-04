//! AWS S3 backend implementation.
//!
//! This backend is optimized for object-storage persistence workloads:
//! CRUD, versioning/history, and bulk operations. It is intentionally not a
//! general-purpose FHIR search/query engine.

mod backend;
mod bulk_export;
mod bulk_provider;
mod bulk_submit;
mod bundle;
mod client;
mod conditional;
mod config;
mod get_retry;
mod keyspace;
mod login_sessions;
mod models;
mod output_store;
mod sof_terminology;
mod storage;
mod submit_worker;
mod subscription_authority;
mod user_settings;

pub use backend::S3Backend;
pub use client::{AwsS3Client, AwsS3ClientOptions, S3Api};
pub use config::{DEFAULT_SCAN_CONCURRENCY, S3BackendConfig, S3TenancyMode};
pub use keyspace::KeyspaceLayout;
pub use output_store::{AccessTokenMode, S3OutputStore};

#[cfg(test)]
mod tests;

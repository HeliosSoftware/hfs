//! HTTP request handlers for FHIR interactions.
//!
//! This module contains handlers for all FHIR REST API interactions:
//!
//! - [`read`] - Read a resource by ID
//! - [`vread`] - Read a specific version of a resource
//! - [`create`] - Create a new resource
//! - [`update`] - Update an existing resource
//! - [`patch`] - Patch a resource
//! - [`delete`] - Delete a resource
//! - [`search`] - Search for resources
//! - [`history`] - Get resource history
//! - [`batch`] - Process a batch/transaction bundle
//! - [`capabilities`] - Get server capabilities (CapabilityStatement)
//! - [`versions`] - Get supported FHIR versions ($versions operation)
//! - [`health`] - Health check endpoint
//! - `dashboard_counts` - The dashboard counters' post-commit write observer
//! - `write_event` - Reporting committed writes to the post-commit write observer

pub mod admin_tenants;
pub mod batch;
pub mod bulk_common;
pub mod bulk_export;
pub mod bulk_submit;
pub mod bulk_submit_jwks;
mod bundle_operation;
pub mod capabilities;
pub mod compartment;
mod conditional_support;
pub mod console_metrics;
pub mod create;
pub mod dashboard_counts;
pub mod delete;
pub mod everything;
pub mod health;
pub mod history;
pub mod meta;
pub mod nl_search;
pub mod patch;
pub mod purge;
pub mod read;
pub mod reindex;
pub mod search;
pub mod smart_discovery;
pub mod sof;
pub(crate) mod subscription_activation;
pub(crate) mod subscription_authority;
#[cfg(feature = "subscriptions")]
pub mod subscriptions;
pub(crate) mod tenant_inventory;
pub(crate) mod terminology_operation;
pub mod update;
pub mod user_settings;
pub mod validate;
pub mod versions;
pub mod vread;
pub(crate) mod write_event;
#[cfg(feature = "subscriptions")]
pub mod ws;

/// Resolves a patient reference from a resource body for audit enrichment.
pub(crate) fn extract_patient_from_resource(
    resource_type: &str,
    resource: &serde_json::Value,
) -> Option<String> {
    let resource_id = resource.get("id").and_then(serde_json::Value::as_str);
    helios_audit::patient::PatientResolver::resolve(
        resource_type,
        resource_id,
        Some(resource),
        None,
    )
}

// Re-export handlers for convenience
pub use batch::batch_handler;
pub use bulk_export::{
    export_cancel_handler, export_download_handler, export_status_handler,
    group_export_kickoff_handler, patient_export_kickoff_handler, system_export_kickoff_handler,
};
pub use bulk_submit::{
    bulk_submit_cancel_handler, bulk_submit_file_handler, bulk_submit_kickoff_handler,
    bulk_submit_poll_handler, bulk_submit_status_kickoff_handler,
};
pub use bulk_submit_jwks::bulk_submit_jwks_handler;
pub use capabilities::capabilities_handler;
pub use compartment::compartment_search_handler;
pub use create::create_handler;
pub use delete::{conditional_delete_handler, delete_handler};
pub use everything::{patient_everything_instance_handler, patient_everything_type_handler};
pub use health::health_handler;
pub use history::{
    delete_instance_history_handler, delete_version_handler, history_instance_handler,
    history_system_handler, history_type_handler,
};
pub use meta::{
    meta_add_handler, meta_delete_handler, meta_instance_handler,
    meta_summary_not_supported_handler, meta_version_handler,
};
pub use nl_search::nl_search_handler;
pub use patch::{conditional_patch_handler, patch_handler};
pub use purge::{purge_instance_handler, purge_type_handler};
pub use read::{head_read_handler, read_handler};
pub use reindex::{
    reindex_cancel_handler, reindex_status_handler, reindex_system_handler, reindex_type_handler,
};
pub use search::{search_get_handler, search_post_handler, search_system_not_supported_handler};
pub use terminology_operation::{terminology_instance_handler, terminology_type_handler};
pub use update::{conditional_update_handler, update_handler};
pub use user_settings::{get_user_settings, patch_user_settings, put_user_settings};
pub use validate::{
    validate_instance_get_handler, validate_instance_post_handler, validate_type_handler,
};
pub use versions::versions_handler;
pub use vread::vread_handler;

//! Only the server moves a Subscription to `active` (#3022).
//!
//! The engine activates a `requested` Subscription by sending the handshake to
//! its endpoint, and writes `active` back to storage once the endpoint accepts
//! it; that write does not pass through these handlers. A client write that
//! says `active` (create, update, patch and the bundle entries) is stored as
//! `requested` instead, so the same handshake runs and the response shows the
//! stored `requested`. An update that leaves a stored `active` Subscription's
//! handshake channel unchanged keeps `active`
//! ([`helios_subscriptions::manager::require_activation_handshake`]).
//!
//! The rule holds whether or not the engine runs: startup rehydration treats a
//! stored `active` as already handshaken.

use helios_fhir::FhirVersion;
use helios_persistence::core::ResourceStorage;
use helios_persistence::tenant::TenantContext;
use serde_json::Value;

use crate::state::AppState;

/// Applies the rule to `resource`, the document about to be stored, which
/// replaces `previous` (`None` for a create, or when the stored resource is not
/// known before the write, as on a conditional update).
pub(crate) fn apply<S>(
    state: &AppState<S>,
    fhir_version: FhirVersion,
    resource_type: &str,
    resource: &mut Value,
    previous: Option<&Value>,
) where
    S: ResourceStorage,
{
    apply_with_default(
        state.config().default_fhir_version,
        fhir_version,
        resource_type,
        resource,
        previous,
    );
}

/// [`apply`] where only the server's default FHIR version is at hand.
#[cfg(feature = "subscriptions")]
pub(crate) fn apply_with_default(
    default_version: FhirVersion,
    fhir_version: FhirVersion,
    resource_type: &str,
    resource: &mut Value,
    previous: Option<&Value>,
) {
    if resource_type == "Subscription" {
        helios_subscriptions::manager::require_activation_handshake(
            resource,
            previous,
            fhir_version,
            default_version,
        );
    }
}

#[cfg(not(feature = "subscriptions"))]
pub(crate) fn apply_with_default(
    _default_version: FhirVersion,
    _fhir_version: FhirVersion,
    _resource_type: &str,
    _resource: &mut Value,
    _previous: Option<&Value>,
) {
}

/// [`apply`] for an update of `id`, reading the stored resource it replaces
/// when the document says `active`. A resource that cannot be read is treated
/// as absent.
pub(crate) async fn apply_to_update<S>(
    state: &AppState<S>,
    tenant: &TenantContext,
    fhir_version: FhirVersion,
    resource_type: &str,
    id: &str,
    resource: &mut Value,
) where
    S: ResourceStorage,
{
    if !cfg!(feature = "subscriptions")
        || resource_type != "Subscription"
        || resource.get("status").and_then(Value::as_str) != Some("active")
    {
        return;
    }
    let previous = state
        .storage()
        .read(tenant, resource_type, id)
        .await
        .ok()
        .flatten();
    apply(
        state,
        fhir_version,
        resource_type,
        resource,
        previous.as_ref().map(|stored| stored.content()),
    );
}

//! FHIR operations invoked from a Bundle entry (#868).
//!
//! A `batch` or `transaction` entry whose `request.url` names an operation runs
//! it when the operation is one of these, through the code the direct route
//! runs, and answers what the direct route answers:
//!
//! - `POST [type]/$validate`, `GET|POST [type]/[id]/$validate`
//! - `GET|POST Patient/$everything`, `GET|POST Patient/[id]/$everything`
//! - the terminology operations forwarded to `HFS_TERMINOLOGY_SERVER` (#4230),
//!   at the URLs `terminology_operation` lists
//!
//! All of them only read. That is why a transaction may run them after its
//! commit, as it does its searches: they have nothing to roll back. A
//! terminology operation that does not depend on what this server stores runs
//! before the commit instead, so that its failure fails the whole bundle. Every
//! other operation URL is left to `batch::refuse_operation_url`, which answers
//! `501`.

use helios_auth::Principal;
use helios_fhir::FhirVersion;
use helios_persistence::core::{ResourceStorage, SearchProvider};
use serde_json::Value;

use crate::error::{RestError, RestResult};
use crate::extractors::TenantExtractor;
use crate::extractors::query_pairs::parse_query_pairs;
use crate::fhir_types::{is_valid_resource_type, is_valid_resource_type_for_version};
use crate::handlers::everything::{EverythingRequest, launch_patient_id, pairs_from_body};
use crate::handlers::terminology_operation::{TerminologyCall, TerminologyOperation};
use crate::handlers::validate::{ValidateInputs, ValidateQuery, run_validation, unwrap_inputs};
use crate::middleware::auth::authorize_entry_operation;
use crate::routing::requirements;
use crate::state::AppState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operation {
    Validate,
    Everything,
    Terminology(&'static TerminologyOperation),
}

impl Operation {
    fn name(self) -> &'static str {
        match self {
            Self::Validate => "$validate",
            Self::Everything => "$everything",
            Self::Terminology(operation) => operation.name,
        }
    }
}

/// An entry's operation invocation, read from its method and URL alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OperationCall {
    operation: Operation,
    method: &'static str,
    resource_type: String,
    id: Option<String>,
    pairs: Vec<(String, String)>,
}

impl OperationCall {
    /// The operation the entry invokes, or `None` when the URL names none that
    /// a Bundle entry runs with this method.
    ///
    /// A relative URL is exactly `[type]/$op` or `[type]/[id]/$op`. An absolute
    /// `http(s)` URL may carry a base path before that, as a mutation entry's
    /// may; the segment before the operation is the type when it names one, and
    /// the id otherwise. The `$` may be percent-encoded.
    pub(super) fn parse(method: &str, url: &str) -> Option<Self> {
        let method = match method {
            "GET" => "GET",
            "POST" => "POST",
            _ => return None,
        };
        let absolute = url::Url::parse(url)
            .ok()
            .filter(|parsed| matches!(parsed.scheme(), "http" | "https"));
        let (path, query) = match &absolute {
            Some(parsed) => (parsed.path(), parsed.query()),
            None => match url.split_once('?') {
                Some((path, query)) => (path, Some(query)),
                None => (url, None),
            },
        };
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let (last, address) = segments.split_last()?;
        let name = last
            .strip_prefix('$')
            .or_else(|| last.strip_prefix("%24"))?;
        // A `$` segment before the last is a malformed URL, which
        // `refuse_operation_url` reports.
        if address
            .iter()
            .any(|segment| segment.starts_with('$') || segment.starts_with("%24"))
        {
            return None;
        }
        let (resource_type, id) = match address {
            [resource_type] => (*resource_type, None),
            [.., resource_type] if absolute.is_some() && is_valid_resource_type(resource_type) => {
                (*resource_type, None)
            }
            [resource_type, id] => (*resource_type, Some(*id)),
            [.., resource_type, id] if absolute.is_some() => (*resource_type, Some(*id)),
            _ => return None,
        };
        let operation = match name {
            "validate" => Operation::Validate,
            "everything" => Operation::Everything,
            _ => Operation::Terminology(TerminologyOperation::find(
                resource_type,
                &format!("${name}"),
            )?),
        };
        let call = Self {
            operation,
            method,
            resource_type: resource_type.to_string(),
            id: id.map(str::to_string),
            pairs: parse_query_pairs(query),
        };
        // Only what the router itself serves: `Observation/$everything` and
        // `GET [type]/$validate` have no route, so they are not dispatched.
        let path = call.path();
        requirements::route_for_path(&path)
            .filter(|pattern| pattern.ends_with(operation.name()))
            .and_then(|pattern| requirements::requirement(pattern, method))?;
        Some(call)
    }

    /// The path of the direct request this entry stands for.
    pub(super) fn path(&self) -> String {
        let (resource_type, operation) = (&self.resource_type, self.operation.name());
        match &self.id {
            Some(id) => format!("/{resource_type}/{id}/{operation}"),
            None => format!("/{resource_type}/{operation}"),
        }
    }

    pub(super) fn method(&self) -> &'static str {
        self.method
    }

    pub(super) fn resource_type(&self) -> &str {
        &self.resource_type
    }

    pub(super) fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    /// The patient a `$everything` answers about, as the direct handler tells
    /// the audit trail; `None` for a walk of every patient and for `$validate`.
    pub(super) fn everything_patient(&self, principal: Option<&Principal>) -> Option<String> {
        match self.operation {
            Operation::Everything => self.id.clone().or_else(|| launch_patient_id(principal)),
            Operation::Validate | Operation::Terminology(_) => None,
        }
    }

    /// Authorizes the call and judges its inputs, reading and writing nothing.
    ///
    /// `context` names the entry in a refusal for want of scope.
    pub(super) fn prepare<S>(
        self,
        state: &AppState<S>,
        tenant: &TenantExtractor,
        fhir_version: FhirVersion,
        principal: Option<&Principal>,
        body: Option<&Value>,
        context: &str,
    ) -> RestResult<PreparedOperation>
    where
        S: ResourceStorage + Send + Sync,
    {
        if let Some(principal) = principal {
            authorize_entry_operation(principal, self.method, &self.path(), context)?;
        }
        // The router's resource-type gate never sees a Bundle entry.
        if !is_valid_resource_type_for_version(&self.resource_type, fhir_version) {
            return Err(RestError::UnknownResourceType {
                resource_type: self.resource_type,
                version: fhir_version,
            });
        }
        // A GET carries its inputs in the URL only.
        let body = body.filter(|_| self.method == "POST");

        match self.operation {
            Operation::Everything => {
                let launch_patient = match self.id {
                    Some(_) => None,
                    None => launch_patient_id(principal),
                };
                let mut pairs = self.pairs;
                if let Some(body) = body {
                    pairs.extend(pairs_from_body(body)?);
                }
                EverythingRequest::prepare(
                    state,
                    tenant,
                    fhir_version,
                    principal,
                    self.id,
                    launch_patient,
                    pairs,
                )
                .map(|request| PreparedOperation::Everything(Box::new(request)))
            }
            Operation::Validate => {
                if let Some(body) = body
                    && body.get("resourceType").and_then(Value::as_str).is_none()
                {
                    return Err(RestError::BadRequest {
                        message: "Resource must contain resourceType".to_string(),
                    });
                }
                let value = |name: &str| {
                    self.pairs
                        .iter()
                        .find(|(key, _)| key == name)
                        .map(|(_, value)| value.clone())
                };
                let query = ValidateQuery {
                    mode: value("mode"),
                    profile: value("profile"),
                };
                let inputs = unwrap_inputs(body.cloned(), &query)?;
                // A GET validates the stored resource; a POST the submitted one.
                let stored_id = self.id.filter(|_| self.method == "GET");
                if stored_id.is_none() {
                    inputs.admit(&self.resource_type)?;
                }
                Ok(PreparedOperation::Validate {
                    resource_type: self.resource_type,
                    stored_id,
                    fhir_version,
                    inputs,
                })
            }
            Operation::Terminology(operation) => {
                TerminologyCall::prepare(state, operation, self.id, self.pairs, body)
                    .map(PreparedOperation::Terminology)
            }
        }
    }
}

/// An operation that was authorized and whose inputs were accepted.
pub(super) enum PreparedOperation {
    Everything(Box<EverythingRequest>),
    Validate {
        resource_type: String,
        /// The stored resource to validate, when the entry submitted none.
        stored_id: Option<String>,
        fhir_version: FhirVersion,
        inputs: ValidateInputs,
    },
    Terminology(TerminologyCall),
}

impl PreparedOperation {
    /// Whether the answer depends on what this server stores. In a transaction
    /// such an operation runs after the commit, to see what the bundle wrote.
    pub(super) fn reads_storage(&self) -> bool {
        match self {
            Self::Everything(_) | Self::Validate { .. } => true,
            Self::Terminology(call) => call.reads_storage(),
        }
    }

    /// Runs the operation and returns the resource it answers with.
    pub(super) async fn execute<S>(
        self,
        state: &AppState<S>,
        tenant: &TenantExtractor,
    ) -> RestResult<Value>
    where
        S: ResourceStorage + SearchProvider + Send + Sync,
    {
        match self {
            Self::Everything(request) => request.execute(state, tenant).await,
            Self::Terminology(call) => call.execute(state, tenant, None).await,
            Self::Validate {
                resource_type,
                stored_id,
                fhir_version,
                mut inputs,
            } => {
                if let Some(id) = stored_id {
                    let stored = state
                        .storage()
                        .read(tenant.context(), &resource_type, &id)
                        .await?
                        .ok_or_else(|| RestError::NotFound {
                            resource_type: resource_type.clone(),
                            id,
                        })?;
                    inputs = inputs.with_resource(stored.content().clone());
                }
                run_validation(
                    state,
                    fhir_version,
                    inputs,
                    &resource_type,
                    tenant.tenant_id(),
                )
                .await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(method: &str, url: &str) -> Option<String> {
        OperationCall::parse(method, url).map(|call| call.path())
    }

    #[test]
    fn dispatched_urls_are_read_as_the_direct_request() {
        for (method, url, expected) in [
            ("POST", "Patient/$validate", "/Patient/$validate"),
            (
                "GET",
                "/Patient/p1/$validate?mode=update",
                "/Patient/p1/$validate",
            ),
            ("GET", "Patient/$everything", "/Patient/$everything"),
            (
                "POST",
                "Patient/p1/%24everything",
                "/Patient/p1/$everything",
            ),
            (
                "GET",
                "https://example.test/a/fhir/Patient/p1/$everything?_count=1",
                "/Patient/p1/$everything",
            ),
            (
                "POST",
                "https://example.test/fhir/Observation/$validate",
                "/Observation/$validate",
            ),
            ("GET", "ValueSet/$expand?url=x", "/ValueSet/$expand"),
            ("POST", "ValueSet/$lookup", "/ValueSet/$lookup"),
            (
                "POST",
                "ValueSet/v1/%24validate-code",
                "/ValueSet/v1/$validate-code",
            ),
        ] {
            let found = parsed(method, url);
            assert_eq!(found.as_deref(), Some(expected), "{url}");
        }
    }

    #[test]
    fn everything_else_is_left_to_the_refusal() {
        for (method, url) in [
            // Not dispatched, writing, or unknown.
            ("POST", "ConceptMap/$closure"),
            ("POST", "CodeSystem/$expand"),
            // Not served: the terminology server cannot be sent the resource.
            ("GET", "ConceptMap/c1/$translate"),
            ("GET", "CodeSystem/c1/$subsumes"),
            ("POST", "$export"),
            ("POST", "Patient/p1/$meta-add"),
            // No such route, or not with this method.
            ("GET", "Patient/$validate"),
            ("GET", "$everything"),
            ("GET", "Observation/o1/$everything"),
            ("PUT", "Patient/p1/$validate"),
            ("DELETE", "Patient/p1/$everything"),
            // A relative URL has no base path to skip.
            ("GET", "fhir/Patient/p1/$everything"),
            ("GET", "Patient/p1/_history/1/$validate"),
            // A misplaced operation segment.
            ("GET", "$export/p1/$validate"),
            ("GET", "Patient/$export/$validate"),
            // Resource URLs.
            ("GET", "Patient/p1"),
            ("GET", ""),
        ] {
            assert_eq!(parsed(method, url), None, "{url}");
        }
    }
}

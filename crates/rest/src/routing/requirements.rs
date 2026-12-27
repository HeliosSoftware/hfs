//! What each FHIR route requires of its caller (#3464).
//!
//! One table names every route of the FHIR router with the method it serves
//! and the authorization it needs. The router is built from it —
//! [`fhir_routes`](super::fhir_routes) refuses to register a route the table
//! does not declare, and to finish while a declared route is unregistered —
//! and [`authz_middleware`](crate::middleware::auth::authz_middleware) reads
//! the requirement of the route a request matched instead of working out the
//! interaction from the shape of the path.
//!
//! A route that is scope-checked also states what a grant confined to the
//! launch patient's compartment may do with it ([`PatientAccess`], #3788), so
//! a route cannot be added without that decision.
//!
//! The table is compiled into the same matcher axum routes with (`matchit`),
//! so a request can be resolved to its route ahead of the router as well:
//! under URL-path tenant routing the authorization layer runs before the
//! tenant prefix is stripped, where axum's `MatchedPath` does not exist yet.

use std::collections::HashMap;
use std::sync::LazyLock;

use axum::routing::MethodFilter;
use helios_auth::FhirOperation;
use helios_auth::FhirOperation::{Create, Delete, Read, Search, Update};

use PatientAccess::{Confined, ConfinedInstance, LaunchPatient, LaunchPatientCompartment, Refused};
use RouteRequirement::{
    Handler, HandlerAdmitsPatientScope, OnCompartmentTarget, OnPathType, OnType, Public,
};

/// The path parameter that binds the resource type of a type-scoped route.
pub const RESOURCE_TYPE_PARAMETER: &str = "{resource_type}";

/// The path parameter that binds the type a compartment search returns.
pub const TARGET_TYPE_PARAMETER: &str = "{target_type}";

/// The path parameter that binds a resource id.
pub const ID_PARAMETER: &str = "{id}";

/// The path parameter that binds the type of the compartment a compartment
/// search runs in.
pub const COMPARTMENT_TYPE_PARAMETER: &str = "{compartment_type}";

/// The path parameter that binds the id of the compartment a compartment
/// search runs in.
pub const COMPARTMENT_ID_PARAMETER: &str = "{compartment_id}";

/// An HTTP method a route is registered for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RouteMethod {
    /// `GET`, which also answers `HEAD` as axum's `get` does.
    Get,
    /// `HEAD`, registered on its own.
    Head,
    /// `POST`.
    Post,
    /// `PUT`.
    Put,
    /// `PATCH`.
    Patch,
    /// `DELETE`.
    Delete,
}

impl RouteMethod {
    /// The method's name as it appears on the request line.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Head => "HEAD",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }

    /// The axum filter that registers a handler for this method.
    pub fn filter(self) -> MethodFilter {
        match self {
            Self::Get => MethodFilter::GET,
            Self::Head => MethodFilter::HEAD,
            Self::Post => MethodFilter::POST,
            Self::Put => MethodFilter::PUT,
            Self::Patch => MethodFilter::PATCH,
            Self::Delete => MethodFilter::DELETE,
        }
    }
}

/// What a grant confined to the launch patient's compartment — one that rests
/// on a `patient/` scope — may do with a scope-checked route (#3788).
///
/// A refusal names what is refused; the text is the start of the `403`
/// message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatientAccess {
    /// Admitted: the handler confines the request to the compartment.
    Confined,
    /// As [`Confined`](Self::Confined), for a route that ends in
    /// [`ID_PARAMETER`]. A segment bound there that begins with `$` or `_` is
    /// not a resource id but the name of an operation or control path no
    /// route serves, and is refused.
    ConfinedInstance,
    /// Admitted when the segment bound as [`ID_PARAMETER`] is the launch
    /// patient. For any other id the named thing is refused.
    LaunchPatient(&'static str),
    /// A compartment search, admitted in the launch patient's own compartment
    /// only: [`COMPARTMENT_TYPE_PARAMETER`] must bind `Patient` and
    /// [`COMPARTMENT_ID_PARAMETER`] the launch patient. A segment bound as
    /// [`TARGET_TYPE_PARAMETER`] that begins with `$` or `_` is refused as in
    /// [`ConfinedInstance`](Self::ConfinedInstance).
    LaunchPatientCompartment,
    /// Refused: the handler cannot confine the request. Names what is
    /// refused.
    Refused(&'static str),
}

/// What a route requires of an authenticated caller.
///
/// A scope-checked route also carries its [`PatientAccess`]. For the others
/// the variant itself says what a token holding only `patient/` scopes may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteRequirement {
    /// Served without authentication. The authorization layer runs no scope
    /// check for it and admits any token, one holding only `patient/` scopes
    /// included.
    Public,
    /// The handler authorizes the caller itself; the authorization layer runs
    /// no scope check. A token holding only `patient/` scopes is refused,
    /// because the route cannot be confined to a patient compartment.
    Handler,
    /// As [`Handler`](Self::Handler), for a route whose handler also confines
    /// a token holding only `patient/` scopes, which is therefore admitted.
    HandlerAdmitsPatientScope,
    /// The interaction, on the resource type the route binds as
    /// [`RESOURCE_TYPE_PARAMETER`].
    OnPathType(FhirOperation, PatientAccess),
    /// The interaction, on the type the route binds as
    /// [`TARGET_TYPE_PARAMETER`]: a compartment search reads the target type,
    /// not the compartment's.
    OnCompartmentTarget(FhirOperation, PatientAccess),
    /// The interaction, on a type the route itself names; `*` is every
    /// resource type.
    OnType(&'static str, FhirOperation, PatientAccess),
}

impl RouteRequirement {
    /// What a compartment-confined grant may do with the route. `None` for a
    /// route that runs no scope check, where no such grant is made.
    pub fn patient_access(self) -> Option<PatientAccess> {
        match self {
            Public | Handler | HandlerAdmitsPatientScope => None,
            OnPathType(_, access) | OnCompartmentTarget(_, access) | OnType(_, _, access) => {
                Some(access)
            }
        }
    }
}

/// One route of the FHIR router: its path template, one method it serves and
/// what that method requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteDeclaration {
    /// The path template, in axum's syntax.
    pub pattern: &'static str,
    /// The method served.
    pub method: RouteMethod,
    /// What the route requires of its caller.
    pub requirement: RouteRequirement,
}

const GET: RouteMethod = RouteMethod::Get;
const HEAD: RouteMethod = RouteMethod::Head;
const POST: RouteMethod = RouteMethod::Post;
const PUT: RouteMethod = RouteMethod::Put;
const PATCH: RouteMethod = RouteMethod::Patch;
const DELETE: RouteMethod = RouteMethod::Delete;

const fn route(
    pattern: &'static str,
    method: RouteMethod,
    requirement: RouteRequirement,
) -> RouteDeclaration {
    RouteDeclaration {
        pattern,
        method,
        requirement,
    }
}

/// The refusal of a type-level `PUT`, `PATCH` or `DELETE`, which resolves its
/// target by criteria the handler cannot vouch for.
const CONDITIONAL_WRITE: &str = "a conditional update, patch or delete";

/// The routes every build of the FHIR router serves.
static FHIR_ROUTES: &[RouteDeclaration] = &[
    // System level.
    route("/metadata", GET, Public),
    route("/$versions", GET, Public),
    route("/health", GET, Public),
    route("/_liveness", GET, Public),
    route("/_readiness", GET, Public),
    route("/.well-known/smart-configuration", GET, Public),
    route("/.well-known/bulk-submit-jwks.json", GET, Public),
    route(
        "/_history",
        GET,
        OnType("*", Search, Refused("system-level history")),
    ),
    route("/_user/settings", GET, Handler),
    route("/_user/settings", PUT, Handler),
    route("/_user/settings", PATCH, Handler),
    route("/$nl-search", POST, Handler),
    route("/", POST, HandlerAdmitsPatientScope),
    route("/", GET, HandlerAdmitsPatientScope),
    route("/_search", GET, Handler),
    route("/_search", POST, Handler),
    // Bulk Data Export.
    route("/$export", GET, Handler),
    route("/$export", POST, Handler),
    route("/Patient/$export", GET, OnType("Patient", Read, Confined)),
    route("/Patient/$export", POST, OnType("Patient", Read, Confined)),
    route(
        "/Patient/$everything",
        GET,
        OnType("Patient", Read, Confined),
    ),
    route(
        "/Patient/$everything",
        POST,
        OnType("Patient", Read, Confined),
    ),
    route(
        "/Patient/{id}/$everything",
        GET,
        OnType("Patient", Read, LaunchPatient("the $everything operation")),
    ),
    route(
        "/Patient/{id}/$everything",
        POST,
        OnType("Patient", Read, LaunchPatient("the $everything operation")),
    ),
    route(
        "/Group/{id}/$export",
        GET,
        OnType("Group", Read, Refused("the $export operation")),
    ),
    route(
        "/Group/{id}/$export",
        POST,
        OnType("Group", Read, Refused("the $export operation")),
    ),
    route("/export-status/{job_id}", GET, HandlerAdmitsPatientScope),
    route("/export-status/{job_id}", DELETE, HandlerAdmitsPatientScope),
    route(
        "/export-file/{job_id}/{part}",
        GET,
        HandlerAdmitsPatientScope,
    ),
    // Bulk Data Submit.
    route("/$bulk-submit", POST, Handler),
    route("/$bulk-submit-status", POST, Handler),
    route("/bulk-submit-status/{poll_token}", GET, Handler),
    route("/bulk-submit-status/{poll_token}", DELETE, Handler),
    route("/bulk-submit-file/{poll_token}/{part}", GET, Handler),
    // `$reindex`, system level.
    route("/$reindex", POST, Handler),
    route("/$reindex-status/{job_id}", GET, Handler),
    route("/$reindex-status/{job_id}", DELETE, Handler),
    // `$validate`.
    route(
        "/{resource_type}/$validate",
        POST,
        OnPathType(Create, Refused("the $validate operation")),
    ),
    route(
        "/{resource_type}/{id}/$validate",
        GET,
        OnPathType(Read, Refused("the $validate operation")),
    ),
    route(
        "/{resource_type}/{id}/$validate",
        POST,
        OnPathType(Create, Refused("the $validate operation")),
    ),
    // Terminology operations, forwarded to `HFS_TERMINOLOGY_SERVER` (#4230).
    // The type-level ones answer from the terminology server's whole content,
    // so they need a search grant on the type. `ValueSet/$lookup` is
    // `CodeSystem/$lookup` under another name and needs that one's grant.
    route(
        "/CodeSystem/$lookup",
        GET,
        OnType("CodeSystem", Search, Refused("the $lookup operation")),
    ),
    route(
        "/CodeSystem/$lookup",
        POST,
        OnType("CodeSystem", Search, Refused("the $lookup operation")),
    ),
    route(
        "/CodeSystem/$validate-code",
        GET,
        OnType(
            "CodeSystem",
            Search,
            Refused("the $validate-code operation"),
        ),
    ),
    route(
        "/CodeSystem/$validate-code",
        POST,
        OnType(
            "CodeSystem",
            Search,
            Refused("the $validate-code operation"),
        ),
    ),
    route(
        "/CodeSystem/$subsumes",
        GET,
        OnType("CodeSystem", Search, Refused("the $subsumes operation")),
    ),
    route(
        "/CodeSystem/$subsumes",
        POST,
        OnType("CodeSystem", Search, Refused("the $subsumes operation")),
    ),
    route(
        "/ValueSet/$expand",
        GET,
        OnType("ValueSet", Search, Refused("the $expand operation")),
    ),
    route(
        "/ValueSet/$expand",
        POST,
        OnType("ValueSet", Search, Refused("the $expand operation")),
    ),
    route(
        "/ValueSet/$validate-code",
        GET,
        OnType("ValueSet", Search, Refused("the $validate-code operation")),
    ),
    route(
        "/ValueSet/$validate-code",
        POST,
        OnType("ValueSet", Search, Refused("the $validate-code operation")),
    ),
    route(
        "/ValueSet/$lookup",
        GET,
        OnType("CodeSystem", Search, Refused("the $lookup operation")),
    ),
    route(
        "/ValueSet/$lookup",
        POST,
        OnType("CodeSystem", Search, Refused("the $lookup operation")),
    ),
    route(
        "/ConceptMap/$translate",
        GET,
        OnType("ConceptMap", Search, Refused("the $translate operation")),
    ),
    route(
        "/ConceptMap/$translate",
        POST,
        OnType("ConceptMap", Search, Refused("the $translate operation")),
    ),
    // These send the stored ValueSet.
    route(
        "/ValueSet/{id}/$expand",
        GET,
        OnType("ValueSet", Read, Refused("the $expand operation")),
    ),
    route(
        "/ValueSet/{id}/$expand",
        POST,
        OnType("ValueSet", Read, Refused("the $expand operation")),
    ),
    route(
        "/ValueSet/{id}/$validate-code",
        GET,
        OnType("ValueSet", Read, Refused("the $validate-code operation")),
    ),
    route(
        "/ValueSet/{id}/$validate-code",
        POST,
        OnType("ValueSet", Read, Refused("the $validate-code operation")),
    ),
    // `$meta`, `$meta-add`, `$meta-delete`.
    route("/$meta", GET, Handler),
    route("/$meta", POST, Handler),
    route(
        "/{resource_type}/$meta",
        GET,
        OnPathType(Read, Refused("the $meta operation")),
    ),
    route(
        "/{resource_type}/$meta",
        POST,
        OnPathType(Read, Refused("the $meta operation")),
    ),
    route(
        "/{resource_type}/{id}/$meta",
        GET,
        OnPathType(Read, Refused("the $meta operation")),
    ),
    route(
        "/{resource_type}/{id}/$meta",
        POST,
        OnPathType(Read, Refused("the $meta operation")),
    ),
    route(
        "/{resource_type}/{id}/_history/{version_id}/$meta",
        GET,
        OnPathType(Read, Refused("the $meta operation")),
    ),
    route(
        "/{resource_type}/{id}/_history/{version_id}/$meta",
        POST,
        OnPathType(Read, Refused("the $meta operation")),
    ),
    route(
        "/{resource_type}/{id}/$meta-add",
        POST,
        OnPathType(Update, Refused("the $meta-add operation")),
    ),
    route(
        "/{resource_type}/{id}/$meta-delete",
        POST,
        OnPathType(Update, Refused("the $meta-delete operation")),
    ),
    // Type level. Search and create confine themselves to the launch
    // patient's compartment.
    route("/{resource_type}", GET, OnPathType(Search, Confined)),
    route("/{resource_type}", POST, OnPathType(Create, Confined)),
    route(
        "/{resource_type}",
        PUT,
        OnPathType(Update, Refused(CONDITIONAL_WRITE)),
    ),
    route(
        "/{resource_type}",
        DELETE,
        OnPathType(Delete, Refused(CONDITIONAL_WRITE)),
    ),
    route(
        "/{resource_type}",
        PATCH,
        OnPathType(Update, Refused(CONDITIONAL_WRITE)),
    ),
    route(
        "/{resource_type}/_search",
        POST,
        OnPathType(Search, Confined),
    ),
    route(
        "/{resource_type}/_history",
        GET,
        OnPathType(Search, Refused("type-level history")),
    ),
    // `$purge` / `$reindex`, type and instance level.
    route("/{resource_type}/$reindex", POST, Handler),
    route("/{resource_type}/$purge", POST, Handler),
    route("/{resource_type}/{id}/$purge", DELETE, Handler),
    // Instance level: the handler checks the stored payload. Instance
    // history is read through a per-version filter. The history deletes
    // would erase versions from before the resource joined the compartment,
    // which the same token may not read.
    route(
        "/{resource_type}/{id}",
        GET,
        OnPathType(Read, ConfinedInstance),
    ),
    route(
        "/{resource_type}/{id}",
        HEAD,
        OnPathType(Read, ConfinedInstance),
    ),
    route(
        "/{resource_type}/{id}",
        PUT,
        OnPathType(Update, ConfinedInstance),
    ),
    route(
        "/{resource_type}/{id}",
        PATCH,
        OnPathType(Update, ConfinedInstance),
    ),
    route(
        "/{resource_type}/{id}",
        DELETE,
        OnPathType(Delete, ConfinedInstance),
    ),
    route(
        "/{resource_type}/{id}/_history",
        GET,
        OnPathType(Read, Confined),
    ),
    route(
        "/{resource_type}/{id}/_history",
        DELETE,
        OnPathType(Delete, Refused("deleting a resource's history")),
    ),
    route(
        "/{resource_type}/{id}/_history/{version_id}",
        GET,
        OnPathType(Read, Confined),
    ),
    route(
        "/{resource_type}/{id}/_history/{version_id}",
        DELETE,
        OnPathType(Delete, Refused("deleting a version of a resource")),
    ),
    // Compartment search: the launch patient's own compartment only.
    route(
        "/{compartment_type}/{compartment_id}/{target_type}",
        GET,
        OnCompartmentTarget(Search, LaunchPatientCompartment),
    ),
    // SQL-on-FHIR.
    route(
        "/OperationDefinition/{id}",
        GET,
        OnType("OperationDefinition", Read, ConfinedInstance),
    ),
    route("/$sql-run", POST, Handler),
    route("/$sql-run", GET, Handler),
    route("/$sql-export", POST, Handler),
    route("/export/{job_id}/status", GET, Handler),
    route("/export/{job_id}/status", DELETE, Handler),
    route("/export/{job_id}/result", GET, Handler),
    route("/export/{job_id}/{filename}", GET, Handler),
];

/// The routes of the subscriptions feature.
///
/// `/ws/subscriptions/bind` is checked as a search on a type named `bind`,
/// which is what the path-shape rule it replaces produced (#3017).
#[cfg(feature = "subscriptions")]
static SUBSCRIPTION_ROUTES: &[RouteDeclaration] = &[
    route(
        "/Subscription/{id}/$status",
        GET,
        OnType("Subscription", Read, Refused("the $status operation")),
    ),
    route(
        "/Subscription/{id}/$events",
        GET,
        OnType("Subscription", Read, Refused("the $events operation")),
    ),
    route(
        "/Subscription/{id}/$get-ws-binding-token",
        GET,
        OnType(
            "Subscription",
            Read,
            Refused("the $get-ws-binding-token operation"),
        ),
    ),
    route(
        "/ws/subscriptions/bind",
        GET,
        OnType(
            "bind",
            Search,
            Refused("the subscription WebSocket endpoint"),
        ),
    ),
];

/// Every route the FHIR router serves in this build.
pub fn declarations() -> impl Iterator<Item = &'static RouteDeclaration> {
    let routes = FHIR_ROUTES.iter();
    #[cfg(feature = "subscriptions")]
    let routes = routes.chain(SUBSCRIPTION_ROUTES.iter());
    routes
}

/// The declared routes, by template and as a path matcher.
struct DeclaredRoutes {
    matcher: matchit::Router<&'static str>,
    by_pattern: HashMap<&'static str, Vec<(RouteMethod, RouteRequirement)>>,
}

static DECLARED: LazyLock<DeclaredRoutes> = LazyLock::new(|| {
    let mut matcher = matchit::Router::new();
    let mut by_pattern: HashMap<&'static str, Vec<(RouteMethod, RouteRequirement)>> =
        HashMap::new();
    for declaration in declarations() {
        let methods = by_pattern.entry(declaration.pattern).or_default();
        if methods.is_empty()
            && let Err(err) = matcher.insert(declaration.pattern, declaration.pattern)
        {
            panic!("route {} cannot be declared: {err}", declaration.pattern);
        }
        methods.push((declaration.method, declaration.requirement));
    }
    DeclaredRoutes {
        matcher,
        by_pattern,
    }
});

/// The declared route a path is dispatched to, as the router's own matcher
/// resolves it. `None` when no declared route matches.
pub fn route_for_path(path: &str) -> Option<&'static str> {
    DECLARED.matcher.at(path).ok().map(|matched| *matched.value)
}

/// The declared route with this template, as axum's `MatchedPath` reports
/// it. `None` for the template of a route outside the table.
pub fn declared_route(template: &str) -> Option<&'static str> {
    DECLARED
        .by_pattern
        .get_key_value(template)
        .map(|(pattern, _)| *pattern)
}

/// What the route with this template declares for exactly this method.
pub fn declared_requirement(pattern: &str, method: RouteMethod) -> Option<RouteRequirement> {
    DECLARED
        .by_pattern
        .get(pattern)?
        .iter()
        .find(|(declared, _)| *declared == method)
        .map(|(_, requirement)| *requirement)
}

/// What the route with this template requires of a request with this method.
///
/// `HEAD` is answered by a route's `GET` handler when the route registers no
/// `HEAD` of its own, as in axum. `None` when the route does not serve the
/// method, which the router answers with `405`.
pub fn requirement(pattern: &str, method: &str) -> Option<RouteRequirement> {
    let methods = DECLARED.by_pattern.get(pattern)?;
    let serving = |name: &str| {
        methods
            .iter()
            .find(|(declared, _)| declared.as_str() == name)
            .map(|(_, requirement)| *requirement)
    };
    match serving(method) {
        Some(requirement) => Some(requirement),
        None if method == "HEAD" => serving("GET"),
        None => None,
    }
}

/// The segment of `path` that the route `pattern` binds as `parameter`
/// (written as in the template, braces included).
///
/// `path` must be a path that `pattern` matched: every template segment is
/// one path segment, so the two are read side by side. The segment is
/// returned as the request spelled it.
pub fn bound_segment<'p>(pattern: &str, path: &'p str, parameter: &str) -> Option<&'p str> {
    pattern
        .split('/')
        .zip(path.split('/'))
        .find(|(template, _)| *template == parameter)
        .map(|(_, segment)| segment)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn a_route_method_is_declared_once() {
        let mut seen = HashSet::new();
        for declaration in declarations() {
            assert!(
                seen.insert((declaration.pattern, declaration.method)),
                "{} {} is declared twice",
                declaration.method.as_str(),
                declaration.pattern
            );
        }
    }

    #[test]
    fn a_requirement_names_a_parameter_its_route_binds() {
        for declaration in declarations() {
            let binds = |parameter: &str| {
                declaration
                    .pattern
                    .split('/')
                    .any(|segment| segment == parameter)
            };
            match declaration.requirement {
                OnPathType(..) => assert!(
                    binds(RESOURCE_TYPE_PARAMETER),
                    "{} binds no resource type",
                    declaration.pattern
                ),
                OnCompartmentTarget(..) => assert!(
                    binds(TARGET_TYPE_PARAMETER),
                    "{} binds no target type",
                    declaration.pattern
                ),
                Public | Handler | HandlerAdmitsPatientScope | OnType(..) => {}
            }
        }
    }

    #[test]
    fn a_patient_access_names_parameters_its_route_binds() {
        for declaration in declarations() {
            let pattern = declaration.pattern;
            let binds = |parameter: &str| pattern.split('/').any(|segment| segment == parameter);
            match declaration.requirement.patient_access() {
                Some(ConfinedInstance) => assert!(
                    pattern.ends_with(ID_PARAMETER),
                    "{pattern} does not end in an id"
                ),
                Some(LaunchPatient(_)) => {
                    assert!(binds(ID_PARAMETER), "{pattern} binds no id");
                    assert!(
                        pattern.starts_with("/Patient/"),
                        "{pattern} is not a Patient route"
                    );
                }
                Some(LaunchPatientCompartment) => {
                    for parameter in [
                        COMPARTMENT_TYPE_PARAMETER,
                        COMPARTMENT_ID_PARAMETER,
                        TARGET_TYPE_PARAMETER,
                    ] {
                        assert!(binds(parameter), "{pattern} binds no {parameter}");
                    }
                }
                Some(Confined | Refused(_)) | None => {}
            }
        }
    }

    #[test]
    fn every_declared_route_resolves_to_itself() {
        for declaration in declarations() {
            let path: String = declaration
                .pattern
                .split('/')
                .map(|segment| match segment {
                    RESOURCE_TYPE_PARAMETER | TARGET_TYPE_PARAMETER => "Observation",
                    "{compartment_type}" => "Encounter",
                    parameter if parameter.starts_with('{') => "x1",
                    fixed => fixed,
                })
                .collect::<Vec<_>>()
                .join("/");
            assert_eq!(route_for_path(&path), Some(declaration.pattern), "{path}");
            assert_eq!(
                declared_route(declaration.pattern),
                Some(declaration.pattern)
            );
            assert_eq!(
                declared_requirement(declaration.pattern, declaration.method),
                Some(declaration.requirement)
            );
        }
    }

    #[test]
    fn a_fixed_segment_wins_over_a_parameter_and_only_where_it_is_routed() {
        for (path, pattern) in [
            ("/Patient/$everything", "/Patient/$everything"),
            ("/Patient/p1/$everything", "/Patient/{id}/$everything"),
            ("/Observation/$everything", "/{resource_type}/{id}"),
            (
                "/Observation/o1/$everything",
                "/{compartment_type}/{compartment_id}/{target_type}",
            ),
            ("/Patient/p1", "/{resource_type}/{id}"),
            (
                "/Patient/p1/Observation",
                "/{compartment_type}/{compartment_id}/{target_type}",
            ),
            ("/Patient/p1/$meta", "/{resource_type}/{id}/$meta"),
            ("/Patient/p1/_history", "/{resource_type}/{id}/_history"),
            (
                "/Observation/o1/_history/$meta",
                "/{resource_type}/{id}/_history/{version_id}",
            ),
            ("/Observation/$purge", "/{resource_type}/$purge"),
            ("/Observation/$reindex-status", "/{resource_type}/{id}"),
            ("/export/j1/result", "/export/{job_id}/result"),
            ("/export/j1/part-0.ndjson", "/export/{job_id}/{filename}"),
            (
                "/export-status/j1/extra",
                "/{compartment_type}/{compartment_id}/{target_type}",
            ),
            ("/OperationDefinition/x", "/OperationDefinition/{id}"),
            ("/", "/"),
        ] {
            assert_eq!(route_for_path(path), Some(pattern), "{path}");
        }
        for path in [
            "/Patient/",
            "/Patient/p1/",
            "/Observation/o1/_history/1/x",
            "/a/b/c/d/e",
        ] {
            assert_eq!(route_for_path(path), None, "{path}");
        }
    }

    #[test]
    fn head_is_served_by_get_and_an_unserved_method_has_no_requirement() {
        assert_eq!(
            requirement("/{resource_type}", "HEAD"),
            Some(OnPathType(Search, Confined))
        );
        assert_eq!(
            requirement("/{resource_type}/{id}", "HEAD"),
            Some(OnPathType(Read, ConfinedInstance))
        );
        assert_eq!(requirement("/{resource_type}/$meta", "PUT"), None);
        assert_eq!(requirement("/{resource_type}/{id}", "POST"), None);
        assert_eq!(requirement("/{resource_type}", "OPTIONS"), None);
        assert_eq!(requirement("/console/metrics/uptime", "GET"), None);
    }

    #[test]
    fn a_parameter_is_read_at_the_position_its_route_binds_it() {
        assert_eq!(
            bound_segment(
                "/{resource_type}/{id}",
                "/Observation/o1",
                RESOURCE_TYPE_PARAMETER
            ),
            Some("Observation")
        );
        assert_eq!(
            bound_segment(
                "/{compartment_type}/{compartment_id}/{target_type}",
                "/Patient/p1/Observation",
                TARGET_TYPE_PARAMETER
            ),
            Some("Observation")
        );
        assert_eq!(
            bound_segment(
                "/Patient/{id}/$everything",
                "/Patient/p1/$everything",
                RESOURCE_TYPE_PARAMETER
            ),
            None
        );
    }
}

use std::fmt;

/// Errors that can occur during authentication and authorization.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    /// No Authorization header present.
    #[error("Missing Authorization header")]
    MissingToken,

    /// Authorization header is malformed.
    #[error("Invalid token format: {0}")]
    InvalidTokenFormat(String),

    /// Token has expired.
    #[error("Token expired")]
    TokenExpired,

    /// Token signature is invalid.
    #[error("Invalid signature")]
    InvalidSignature,

    /// JWT algorithm is not in the allowed list.
    #[error("Unsupported algorithm: {alg}")]
    UnsupportedAlgorithm {
        /// The algorithm that was rejected.
        alg: String,
    },

    /// Key ID from JWT header not found in JWKS.
    #[error("Unknown key ID: {kid}")]
    UnknownKid {
        /// The key ID that was not found.
        kid: String,
    },

    /// Authenticated principal lacks required scopes.
    #[error("Forbidden: insufficient scope for {operation} on {resource_type}")]
    Forbidden {
        /// The FHIR resource type.
        resource_type: String,
        /// The operation that was attempted.
        operation: String,
    },

    /// The operation is granted only by a `patient/` scope, but the token
    /// carries no usable patient launch context to confine it to.
    ///
    /// A `patient/` scope is access to one patient's compartment; without a
    /// `patient` claim naming that patient there is nothing to confine to, so
    /// the scope is refused rather than widened to `user/` (#1618).
    #[error(
        "Forbidden: {operation} on {resource_type} is granted only by a patient/ scope and the token has no usable patient launch context"
    )]
    PatientContextRequired {
        /// The FHIR resource type.
        resource_type: String,
        /// The operation that was attempted.
        operation: String,
    },

    /// The request carried a web-UI session cookie but came from another
    /// origin, so the session was not allowed to authorize it.
    #[error(
        "Cross-origin request refused: the session cookie does not authorize a request from another origin"
    )]
    CrossOriginRefused,

    /// Failed to fetch JWKS from the endpoint.
    #[error("JWKS fetch error: {0}")]
    JwksFetchError(String),

    /// General token validation error.
    #[error("Token validation error: {0}")]
    ValidationError(String),

    /// Internal error in the auth subsystem.
    #[error("Internal auth error: {0}")]
    InternalError(String),
}

/// The kind of FHIR operation being performed, used for scope checking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FhirOperation {
    /// Read a resource by ID.
    Read,
    /// Search for resources.
    Search,
    /// Create a new resource.
    Create,
    /// Update an existing resource.
    Update,
    /// Delete a resource.
    Delete,
}

impl fmt::Display for FhirOperation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FhirOperation::Read => write!(f, "read"),
            FhirOperation::Search => write!(f, "search"),
            FhirOperation::Create => write!(f, "create"),
            FhirOperation::Update => write!(f, "update"),
            FhirOperation::Delete => write!(f, "delete"),
        }
    }
}

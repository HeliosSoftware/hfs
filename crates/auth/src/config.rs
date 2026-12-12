use std::env;
use std::sync::Arc;

use crate::outbound::{OutboundAuthProvider, provider_from_token};

/// Configuration for the authentication and authorization subsystem.
///
/// `Debug` is hand-written (#2149): the web client secret and the outbound
/// bearer token print as `[redacted]`, and every URL goes through
/// [`redact_url`].
#[derive(Clone)]
pub struct AuthConfig {
    /// Master switch — when false, all auth is bypassed.
    pub enabled: bool,
    /// JWKS endpoint URL. Required when `enabled` is true.
    pub jwks_url: Option<String>,
    /// Expected JWT issuer (`iss` claim). Validated if set.
    pub expected_issuer: Option<String>,
    /// Expected JWT audience (`aud` claim). Validated if set.
    ///
    /// **Recommended for production.** Without audience validation, any valid
    /// token from the same issuer is accepted — even tokens intended for a
    /// different service. Set `HFS_AUTH_AUDIENCE` to restrict accepted tokens
    /// to those explicitly issued for this server.
    pub expected_audience: Option<String>,
    /// JWT claim name used to extract the tenant ID.
    pub tenant_claim: String,
    /// JWT claim carrying the SMART launch patient (`HFS_AUTH_PATIENT_CLAIM`,
    /// default `patient`).
    pub patient_claim: String,
    /// JWT claim carrying the SMART launch encounter (`HFS_AUTH_ENCOUNTER_CLAIM`,
    /// default `encounter`).
    pub encounter_claim: String,
    /// JWT claim carrying the SMART `fhirUser` (`HFS_AUTH_FHIR_USER_CLAIM`,
    /// default `fhirUser`).
    pub fhir_user_claim: String,
    /// Comma-separated list of allowed JWT signing algorithms.
    pub allowed_algorithms: Vec<String>,
    /// Minimum interval (seconds) between JWKS refreshes.
    pub jwks_min_refresh_interval: u64,

    // SMART discovery endpoint fields
    /// Token endpoint URL for `/.well-known/smart-configuration`.
    pub smart_token_endpoint: Option<String>,
    /// Authorization endpoint URL.
    pub smart_authorize_endpoint: Option<String>,
    /// JWKS URL for the discovery document (may differ from `jwks_url`).
    pub smart_jwks_url: Option<String>,
    /// Introspection endpoint URL.
    pub smart_introspection_endpoint: Option<String>,
    /// Management endpoint URL.
    pub smart_management_endpoint: Option<String>,
    /// Registration endpoint URL.
    pub smart_registration_endpoint: Option<String>,
    /// Revocation endpoint URL.
    pub smart_revocation_endpoint: Option<String>,

    /// Static bearer token attached to outbound server-to-server requests
    /// (e.g., subscription notification dispatch). When set, an
    /// `Authorization: Bearer <token>` header is added to outbound calls.
    /// Subscription-supplied headers take precedence.
    pub outbound_bearer_token: Option<String>,

    // Interactive browser login for the web UI (issue #1449). Only consulted
    // when `enabled` is true; the flow is off unless `web_client_id` is set.
    /// OAuth client id registered at the IdP for the web UI's Authorization
    /// Code + PKCE login (e.g. `hfs-web`). Unset disables the browser login.
    pub web_client_id: Option<String>,
    /// Client secret for a confidential web client. A public client (PKCE
    /// only, the default) leaves this unset.
    pub web_client_secret: Option<String>,
    /// The `redirect_uri` registered at the IdP. Unset means
    /// `{HFS_BASE_URL}/ui/callback`, which the server fills in at startup.
    pub web_redirect_uri: Option<String>,
    /// Scopes requested at authorization. Defaults to `openid profile email`.
    pub web_scopes: String,
    /// Whether the session cookie carries the `Secure` attribute. Defaults to
    /// true; turn off only for plain-HTTP local development.
    pub web_cookie_secure: bool,
    /// The IdP's end-session (RP-initiated logout) endpoint. Discovered from
    /// `.well-known/openid-configuration` when unset.
    pub smart_end_session_endpoint: Option<String>,
    /// Refuses a token that carries no tenant claim
    /// (`HFS_AUTH_REQUIRE_TENANT_CLAIM`, default `false`), instead of letting
    /// the request fall back to the default tenant. A token whose resource
    /// and operation scopes are all `system/` scopes is exempt
    /// ([`ScopeSet::is_system_only`](crate::ScopeSet::is_system_only)) from
    /// that refusal only: the REST layer keeps it off the default tenant too,
    /// refusing it on tenant-scoped routes.
    pub require_tenant_claim: bool,
}

/// Returns `url` without anything that can carry a credential: userinfo,
/// query, and fragment are each replaced by a `[redacted]` marker; a value
/// that does not parse as a URL is replaced wholesale (#2149).
///
/// Same output shape as `helios_observability::redact::redact_url`, but built
/// on the `url` parser `reqwest` already brings in, so this crate keeps no
/// workspace dependencies. Parsing is stricter than that helper's string
/// scan: `https://u:a?b@host/` (a password holding `?`) does not parse and is
/// redacted whole rather than cut at the `?`.
pub(crate) fn redact_url(url: &str) -> String {
    const REDACTED: &str = "[redacted]";
    let Ok(mut parsed) = reqwest::Url::parse(url) else {
        return REDACTED.to_owned();
    };
    let userinfo = !parsed.username().is_empty() || parsed.password().is_some();
    let query = parsed.query().is_some();
    let fragment = parsed.fragment().is_some();
    if parsed.set_username("").is_err() || parsed.set_password(None).is_err() {
        return REDACTED.to_owned();
    }
    parsed.set_query(None);
    parsed.set_fragment(None);
    let mut out = parsed.to_string();
    if userinfo {
        match out.find("://") {
            Some(at) => out.insert_str(at + 3, "[redacted]@"),
            None => return REDACTED.to_owned(),
        }
    }
    if query {
        out.push_str("?[redacted]");
    }
    if fragment {
        out.push_str("#[redacted]");
    }
    out
}

impl std::fmt::Debug for AuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Destructured without `..` so a new field fails to compile until it
        // is classified as secret or not.
        let Self {
            enabled,
            jwks_url,
            expected_issuer,
            expected_audience,
            tenant_claim,
            patient_claim,
            encounter_claim,
            fhir_user_claim,
            allowed_algorithms,
            jwks_min_refresh_interval,
            smart_token_endpoint,
            smart_authorize_endpoint,
            smart_jwks_url,
            smart_introspection_endpoint,
            smart_management_endpoint,
            smart_registration_endpoint,
            smart_revocation_endpoint,
            outbound_bearer_token,
            web_client_id,
            web_client_secret,
            web_redirect_uri,
            web_scopes,
            web_cookie_secure,
            smart_end_session_endpoint,
            require_tenant_claim,
        } = self;
        let url = |value: &Option<String>| value.as_deref().map(redact_url);
        f.debug_struct("AuthConfig")
            .field("enabled", enabled)
            .field("jwks_url", &url(jwks_url))
            .field("expected_issuer", expected_issuer)
            .field("expected_audience", expected_audience)
            .field("tenant_claim", tenant_claim)
            .field("patient_claim", patient_claim)
            .field("encounter_claim", encounter_claim)
            .field("fhir_user_claim", fhir_user_claim)
            .field("allowed_algorithms", allowed_algorithms)
            .field("jwks_min_refresh_interval", jwks_min_refresh_interval)
            .field("smart_token_endpoint", &url(smart_token_endpoint))
            .field("smart_authorize_endpoint", &url(smart_authorize_endpoint))
            .field("smart_jwks_url", &url(smart_jwks_url))
            .field(
                "smart_introspection_endpoint",
                &url(smart_introspection_endpoint),
            )
            .field("smart_management_endpoint", &url(smart_management_endpoint))
            .field(
                "smart_registration_endpoint",
                &url(smart_registration_endpoint),
            )
            .field("smart_revocation_endpoint", &url(smart_revocation_endpoint))
            .field(
                "outbound_bearer_token",
                &outbound_bearer_token.as_ref().map(|_| "[redacted]"),
            )
            .field("web_client_id", web_client_id)
            .field(
                "web_client_secret",
                &web_client_secret.as_ref().map(|_| "[redacted]"),
            )
            .field("web_redirect_uri", &url(web_redirect_uri))
            .field("web_scopes", web_scopes)
            .field("web_cookie_secure", web_cookie_secure)
            .field(
                "smart_end_session_endpoint",
                &url(smart_end_session_endpoint),
            )
            .field("require_tenant_claim", require_tenant_claim)
            .finish()
    }
}

/// Reads an on/off value: `true`/`false`, `1`/`0`, `yes`/`no`, `on`/`off`,
/// in any case and with surrounding whitespace ignored.
fn parse_switch(value: &str) -> Option<bool> {
    const ON: [&str; 4] = ["true", "1", "yes", "on"];
    const OFF: [&str; 4] = ["false", "0", "no", "off"];
    let value = value.trim();
    if ON.iter().any(|on| value.eq_ignore_ascii_case(on)) {
        Some(true)
    } else if OFF.iter().any(|off| value.eq_ignore_ascii_case(off)) {
        Some(false)
    } else {
        None
    }
}

/// Reads the on/off variable `name`. An unset or blank variable is `default`;
/// a value [`parse_switch`] does not recognise is an error naming the variable
/// and the value. A value that is not Unicode is an error too: read as unset,
/// it would turn a setting the operator made into the default.
fn switch_from_env(name: &str, default: bool) -> Result<bool, String> {
    let Some(value) = env::var_os(name) else {
        return Ok(default);
    };
    let value = value.into_string().map_err(|value| {
        format!(
            "{name}={value:?} is not valid Unicode; \
             use true, false, 1, 0, yes, no, on or off"
        )
    })?;
    if value.trim().is_empty() {
        return Ok(default);
    }
    parse_switch(&value).ok_or_else(|| {
        format!(
            "{name}={value:?} is not a recognised value; \
             use true, false, 1, 0, yes, no, on or off"
        )
    })
}

impl AuthConfig {
    /// Load configuration from environment variables.
    ///
    /// An on/off variable with an unrecognised value reads as the protective
    /// setting; [`env_value_errors`](Self::env_value_errors) reports it.
    pub fn from_env() -> Self {
        Self {
            enabled: switch_from_env("HFS_AUTH_ENABLED", false).unwrap_or(true),
            jwks_url: env::var("HFS_AUTH_JWKS_URL").ok(),
            expected_issuer: env::var("HFS_AUTH_ISSUER").ok(),
            expected_audience: env::var("HFS_AUTH_AUDIENCE").ok(),
            // A blank value falls back to the default: an empty claim name
            // would match a `""` key, which for the tenant claim reads every
            // token as claimless and serves every tenant from the default.
            tenant_claim: claim_name_from_env("HFS_AUTH_TENANT_CLAIM", "tenant_id"),
            patient_claim: claim_name_from_env("HFS_AUTH_PATIENT_CLAIM", "patient"),
            encounter_claim: claim_name_from_env("HFS_AUTH_ENCOUNTER_CLAIM", "encounter"),
            fhir_user_claim: claim_name_from_env("HFS_AUTH_FHIR_USER_CLAIM", "fhirUser"),
            allowed_algorithms: env::var("HFS_AUTH_ALGORITHMS")
                .unwrap_or_else(|_| "RS256,RS384,ES256,ES384".to_string())
                .split(',')
                .map(|s| s.trim().to_string())
                .collect(),
            jwks_min_refresh_interval: match env::var("HFS_AUTH_JWKS_MIN_REFRESH_INTERVAL") {
                Ok(value) => value.trim().parse().unwrap_or_else(|_| {
                    tracing::warn!(
                        value = %value,
                        "HFS_AUTH_JWKS_MIN_REFRESH_INTERVAL is not a number of seconds; using 10"
                    );
                    10
                }),
                Err(_) => 10,
            },
            smart_token_endpoint: env::var("HFS_SMART_TOKEN_ENDPOINT").ok(),
            smart_authorize_endpoint: env::var("HFS_SMART_AUTHORIZE_ENDPOINT").ok(),
            smart_jwks_url: env::var("HFS_SMART_JWKS_URL").ok(),
            smart_introspection_endpoint: env::var("HFS_SMART_INTROSPECTION_ENDPOINT").ok(),
            smart_management_endpoint: env::var("HFS_SMART_MANAGEMENT_ENDPOINT").ok(),
            smart_registration_endpoint: env::var("HFS_SMART_REGISTRATION_ENDPOINT").ok(),
            smart_revocation_endpoint: env::var("HFS_SMART_REVOCATION_ENDPOINT").ok(),
            outbound_bearer_token: env::var("HFS_OUTBOUND_BEARER_TOKEN").ok(),
            web_client_id: env::var("HFS_UI_LOGIN_CLIENT_ID")
                .ok()
                .filter(|v| !v.trim().is_empty()),
            web_client_secret: env::var("HFS_UI_LOGIN_CLIENT_SECRET")
                .ok()
                .filter(|v| !v.trim().is_empty()),
            web_redirect_uri: env::var("HFS_UI_LOGIN_REDIRECT_URI")
                .ok()
                .filter(|v| !v.trim().is_empty()),
            web_scopes: env::var("HFS_UI_LOGIN_SCOPES")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "openid profile email".to_string()),
            web_cookie_secure: switch_from_env("HFS_UI_LOGIN_COOKIE_SECURE", true).unwrap_or(true),
            smart_end_session_endpoint: env::var("HFS_SMART_END_SESSION_ENDPOINT").ok(),
            require_tenant_claim: switch_from_env("HFS_AUTH_REQUIRE_TENANT_CLAIM", false)
                .unwrap_or(true),
        }
    }

    /// Describes every on/off auth variable whose value is not a recognised
    /// spelling, one message per variable.
    ///
    /// [`from_env`](Self::from_env) reads such a value as the protective
    /// setting (authentication on, `Secure` cookie, tenant claim required), so
    /// a server that skips this check does not start open. A server should
    /// refuse to start when the list is not empty.
    pub fn env_value_errors() -> Vec<String> {
        [
            ("HFS_AUTH_ENABLED", false),
            ("HFS_UI_LOGIN_COOKIE_SECURE", true),
            ("HFS_AUTH_REQUIRE_TENANT_CLAIM", false),
        ]
        .into_iter()
        .filter_map(|(name, default)| switch_from_env(name, default).err())
        .collect()
    }

    /// Build an outbound auth provider from this config.
    ///
    /// Returns a [`StaticBearerOutboundAuthProvider`](crate::StaticBearerOutboundAuthProvider)
    /// when [`outbound_bearer_token`](Self::outbound_bearer_token) is set,
    /// otherwise a [`NoOpOutboundAuthProvider`](crate::NoOpOutboundAuthProvider).
    pub fn outbound_provider(&self) -> Arc<dyn OutboundAuthProvider> {
        provider_from_token(self.outbound_bearer_token.as_deref())
    }

    /// Validates that an enabled configuration is internally coherent,
    /// accumulating every problem rather than reporting only the first.
    ///
    /// A disabled configuration is always valid — nothing below is consulted
    /// when auth is bypassed.
    ///
    /// These invariants previously lived only in the `hfs` binary's startup
    /// path, which meant any *other* embedder of the library crates — the
    /// integration harnesses, downstream users — could build an enabled
    /// `AuthConfig` with no pinned issuer and never be told. Since the issuer is
    /// what qualifies a subject into a per-user identity (see
    /// `helios_rest::extractors::UserKey`), an unpinned issuer makes that
    /// identity depend on an unvalidated token claim. Keeping the check on the
    /// type means it holds for every caller.
    ///
    /// Audience is deliberately *not* required: an open demo deployment
    /// legitimately accepts any token from its issuer. Callers should warn.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        if !self.enabled {
            return Ok(());
        }

        let mut errors = Vec::new();
        if self.jwks_url.as_deref().unwrap_or("").trim().is_empty() {
            errors.push("HFS_AUTH_JWKS_URL is required when HFS_AUTH_ENABLED=true".to_string());
        }
        if self
            .expected_issuer
            .as_deref()
            .unwrap_or("")
            .trim()
            .is_empty()
        {
            errors.push(
                "HFS_AUTH_ISSUER is required when HFS_AUTH_ENABLED=true (it pins the `iss` \
                 claim, which qualifies every per-user identity)"
                    .to_string(),
            );
        }
        if self.allowed_algorithms.is_empty() {
            errors.push("HFS_AUTH_ALGORITHMS must list at least one signing algorithm".to_string());
        }
        if self.jwks_min_refresh_interval == 0 {
            errors.push(
                "HFS_AUTH_JWKS_MIN_REFRESH_INTERVAL must be at least 1 second: it bounds the \
                 JWKS fetches an unknown kid can trigger and the background refresh's retries"
                    .to_string(),
            );
        }
        if self.tenant_claim.trim().is_empty() {
            errors.push(
                "HFS_AUTH_TENANT_CLAIM must not be blank (it names the claim that binds a \
                 token to its tenant)"
                    .to_string(),
            );
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

/// Reads a claim-name variable, treating a blank value as unset and dropping
/// surrounding whitespace: a padded name (`" tenant_id "`) matches no claim,
/// which for the tenant claim is the same collapse as a blank one.
fn claim_name_from_env(key: &str, default: &str) -> String {
    env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            jwks_url: None,
            expected_issuer: None,
            expected_audience: None,
            tenant_claim: "tenant_id".to_string(),
            patient_claim: "patient".to_string(),
            encounter_claim: "encounter".to_string(),
            fhir_user_claim: "fhirUser".to_string(),
            allowed_algorithms: vec![
                "RS256".to_string(),
                "RS384".to_string(),
                "ES256".to_string(),
                "ES384".to_string(),
            ],
            jwks_min_refresh_interval: 10,
            smart_token_endpoint: None,
            smart_authorize_endpoint: None,
            smart_jwks_url: None,
            smart_introspection_endpoint: None,
            smart_management_endpoint: None,
            smart_registration_endpoint: None,
            smart_revocation_endpoint: None,
            outbound_bearer_token: None,
            web_client_id: None,
            web_client_secret: None,
            web_redirect_uri: None,
            web_scopes: "openid profile email".to_string(),
            web_cookie_secure: true,
            smart_end_session_endpoint: None,
            require_tenant_claim: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{LazyLock, Mutex};

    static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    #[test]
    fn redact_url_strips_userinfo_query_and_fragment() {
        assert_eq!(
            redact_url("https://user:pw-s3cret@idp.example/jwks?key=q-s3cret#f-s3cret"),
            "https://[redacted]@idp.example/jwks?[redacted]#[redacted]"
        );
        assert_eq!(
            redact_url("https://idp.example/realms/x/certs"),
            "https://idp.example/realms/x/certs"
        );
        // A password containing `?` would otherwise be read as host:port.
        assert_eq!(redact_url("https://u:a?b@idp.example/"), "[redacted]");
        assert_eq!(redact_url("not a url"), "[redacted]");
    }

    #[test]
    fn debug_redacts_secrets_and_url_credentials() {
        let config = AuthConfig {
            jwks_url: Some("https://jwks-user:jwks-s3cret@idp.example/certs".to_string()),
            smart_token_endpoint: Some("https://idp.example/token?code=tok-q-s3cret".to_string()),
            outbound_bearer_token: Some("outbound-s3cret".to_string()),
            web_client_id: Some("hfs-web".to_string()),
            web_client_secret: Some("client-s3cret".to_string()),
            ..AuthConfig::default()
        };
        let out = format!("{config:?}");
        for secret in [
            "jwks-s3cret",
            "jwks-user",
            "tok-q-s3cret",
            "outbound-s3cret",
            "client-s3cret",
        ] {
            assert!(!out.contains(secret), "{secret} leaked: {out}");
        }
        assert!(out.contains("hfs-web"), "{out}");
        assert!(out.contains("idp.example/certs"), "{out}");
    }

    const AUTH_ENV_KEYS: &[&str] = &[
        "HFS_AUTH_ENABLED",
        "HFS_AUTH_JWKS_URL",
        "HFS_AUTH_ISSUER",
        "HFS_AUTH_AUDIENCE",
        "HFS_AUTH_TENANT_CLAIM",
        "HFS_AUTH_PATIENT_CLAIM",
        "HFS_AUTH_ENCOUNTER_CLAIM",
        "HFS_AUTH_FHIR_USER_CLAIM",
        "HFS_AUTH_ALGORITHMS",
        "HFS_AUTH_JWKS_MIN_REFRESH_INTERVAL",
        "HFS_AUTH_REQUIRE_TENANT_CLAIM",
        "HFS_SMART_TOKEN_ENDPOINT",
        "HFS_SMART_AUTHORIZE_ENDPOINT",
        "HFS_SMART_JWKS_URL",
        "HFS_SMART_INTROSPECTION_ENDPOINT",
        "HFS_SMART_MANAGEMENT_ENDPOINT",
        "HFS_SMART_REGISTRATION_ENDPOINT",
        "HFS_SMART_REVOCATION_ENDPOINT",
        "HFS_OUTBOUND_BEARER_TOKEN",
    ];

    fn clear_auth_env() {
        for key in AUTH_ENV_KEYS {
            unsafe { env::remove_var(key) };
        }
    }

    #[test]
    fn test_from_env_defaults() {
        let _guard = ENV_LOCK.lock().expect("env lock poisoned");
        clear_auth_env();

        let config = AuthConfig::from_env();
        assert!(!config.enabled);
        assert_eq!(config.tenant_claim, "tenant_id");
        assert_eq!(config.patient_claim, "patient");
        assert_eq!(config.encounter_claim, "encounter");
        assert_eq!(config.fhir_user_claim, "fhirUser");
        assert_eq!(config.jwks_min_refresh_interval, 10);
        assert_eq!(
            config.allowed_algorithms,
            vec!["RS256", "RS384", "ES256", "ES384"]
        );
        assert!(!config.require_tenant_claim);
    }

    /// The tenant-claim requirement is off unless switched on.
    #[test]
    fn test_from_env_require_tenant_claim() {
        let _guard = ENV_LOCK.lock().expect("env lock poisoned");
        clear_auth_env();
        assert!(!AuthConfig::from_env().require_tenant_claim);
        assert!(!AuthConfig::default().require_tenant_claim);

        for on in ["true", "TRUE", "1", "yes", "on", " true "] {
            unsafe { env::set_var("HFS_AUTH_REQUIRE_TENANT_CLAIM", on) };
            assert!(AuthConfig::from_env().require_tenant_claim, "{on:?}");
            assert!(AuthConfig::env_value_errors().is_empty(), "{on:?}");
        }
        for off in ["false", "0", "no", "off", "", "  "] {
            unsafe { env::set_var("HFS_AUTH_REQUIRE_TENANT_CLAIM", off) };
            assert!(!AuthConfig::from_env().require_tenant_claim, "{off:?}");
            assert!(AuthConfig::env_value_errors().is_empty(), "{off:?}");
        }
        // An unrecognised value is reported, and reads as the protective
        // setting for an embedder that skips the check.
        for unknown in ["enabled", "tru", "2", "true false"] {
            unsafe { env::set_var("HFS_AUTH_REQUIRE_TENANT_CLAIM", unknown) };
            assert!(AuthConfig::from_env().require_tenant_claim, "{unknown:?}");
            let errors = AuthConfig::env_value_errors();
            assert_eq!(errors.len(), 1, "{unknown:?}: {errors:?}");
            assert!(
                errors[0].contains("HFS_AUTH_REQUIRE_TENANT_CLAIM"),
                "{errors:?}"
            );
            assert!(errors[0].contains(unknown), "{errors:?}");
        }

        clear_auth_env();
    }

    #[test]
    fn test_from_env_launch_context_claim_names() {
        let _guard = ENV_LOCK.lock().expect("env lock poisoned");
        clear_auth_env();

        unsafe {
            env::set_var("HFS_AUTH_PATIENT_CLAIM", "launch_patient");
            env::set_var("HFS_AUTH_ENCOUNTER_CLAIM", "launch_encounter");
            env::set_var("HFS_AUTH_FHIR_USER_CLAIM", "fhir_user");
        }
        let config = AuthConfig::from_env();
        assert_eq!(config.patient_claim, "launch_patient");
        assert_eq!(config.encounter_claim, "launch_encounter");
        assert_eq!(config.fhir_user_claim, "fhir_user");

        // A blank value is as absent as a missing one.
        unsafe {
            env::set_var("HFS_AUTH_PATIENT_CLAIM", "  ");
            env::set_var("HFS_AUTH_ENCOUNTER_CLAIM", "");
            env::set_var("HFS_AUTH_FHIR_USER_CLAIM", "\t");
        }
        let config = AuthConfig::from_env();
        assert_eq!(config.patient_claim, "patient");
        assert_eq!(config.encounter_claim, "encounter");
        assert_eq!(config.fhir_user_claim, "fhirUser");

        clear_auth_env();
    }

    /// The tenant claim is read like the launch-context claims: a blank value
    /// falls back to `tenant_id` and a padded one is trimmed, so neither names
    /// a claim no token carries (#2706).
    #[test]
    fn test_from_env_tenant_claim_name() {
        let _guard = ENV_LOCK.lock().expect("env lock poisoned");
        clear_auth_env();

        unsafe { env::set_var("HFS_AUTH_TENANT_CLAIM", "org") };
        assert_eq!(AuthConfig::from_env().tenant_claim, "org");

        for blank in ["", "   ", "\t"] {
            unsafe { env::set_var("HFS_AUTH_TENANT_CLAIM", blank) };
            assert_eq!(AuthConfig::from_env().tenant_claim, "tenant_id");
        }

        unsafe {
            env::set_var("HFS_AUTH_TENANT_CLAIM", " org ");
            env::set_var("HFS_AUTH_PATIENT_CLAIM", " launch_patient\n");
        }
        let config = AuthConfig::from_env();
        assert_eq!(config.tenant_claim, "org");
        assert_eq!(config.patient_claim, "launch_patient");

        clear_auth_env();
    }

    #[test]
    fn test_from_env_enabled_spellings() {
        let _guard = ENV_LOCK.lock().expect("env lock poisoned");
        clear_auth_env();

        for on in ["true", "TRUE", "1", "yes", "On", " true ", "true\n", "\ton"] {
            unsafe { env::set_var("HFS_AUTH_ENABLED", on) };
            assert!(AuthConfig::from_env().enabled, "{on:?} must enable");
            assert!(AuthConfig::env_value_errors().is_empty(), "{on:?}");
        }
        for off in ["false", "False", "0", "no", "OFF", " false ", "", "  "] {
            unsafe { env::set_var("HFS_AUTH_ENABLED", off) };
            assert!(!AuthConfig::from_env().enabled, "{off:?} must disable");
            assert!(AuthConfig::env_value_errors().is_empty(), "{off:?}");
        }

        clear_auth_env();
    }

    #[test]
    fn test_from_env_unrecognised_enabled_value_does_not_disable() {
        let _guard = ENV_LOCK.lock().expect("env lock poisoned");
        clear_auth_env();

        for unknown in ["enabled", "tru", "2", "y", "true false"] {
            unsafe { env::set_var("HFS_AUTH_ENABLED", unknown) };
            assert!(
                AuthConfig::from_env().enabled,
                "{unknown:?} must not disable"
            );
            let errors = AuthConfig::env_value_errors();
            assert_eq!(errors.len(), 1, "{unknown:?}: {errors:?}");
            assert!(errors[0].contains("HFS_AUTH_ENABLED"), "{errors:?}");
            assert!(errors[0].contains(unknown), "{errors:?}");
        }

        clear_auth_env();
    }

    #[cfg(unix)]
    #[test]
    fn test_from_env_non_unicode_switch_value_is_refused() {
        use std::os::unix::ffi::OsStringExt;

        let _guard = ENV_LOCK.lock().expect("env lock poisoned");
        clear_auth_env();
        unsafe { env::remove_var("HFS_UI_LOGIN_COOKIE_SECURE") };

        // "true" followed by a Latin-1 no-break space, and a lone 0xFF.
        for bytes in [
            b"true\xa0".to_vec(),
            b"\xff".to_vec(),
            b"false\xff".to_vec(),
        ] {
            let value = std::ffi::OsString::from_vec(bytes);
            unsafe { env::set_var("HFS_AUTH_ENABLED", &value) };
            assert!(AuthConfig::from_env().enabled, "{value:?} must not disable");
            let errors = AuthConfig::env_value_errors();
            assert_eq!(errors.len(), 1, "{value:?}: {errors:?}");
            assert!(errors[0].contains("HFS_AUTH_ENABLED"), "{errors:?}");
            assert!(errors[0].contains("not valid Unicode"), "{errors:?}");
        }
        clear_auth_env();

        unsafe {
            env::set_var(
                "HFS_UI_LOGIN_COOKIE_SECURE",
                std::ffi::OsString::from_vec(b"false\xa0".to_vec()),
            )
        };
        assert!(AuthConfig::from_env().web_cookie_secure);
        let errors = AuthConfig::env_value_errors();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("HFS_UI_LOGIN_COOKIE_SECURE"),
            "{errors:?}"
        );

        unsafe { env::remove_var("HFS_UI_LOGIN_COOKIE_SECURE") };
        clear_auth_env();
    }

    #[test]
    fn test_from_env_cookie_secure_spellings() {
        let _guard = ENV_LOCK.lock().expect("env lock poisoned");
        clear_auth_env();
        unsafe { env::remove_var("HFS_UI_LOGIN_COOKIE_SECURE") };

        assert!(AuthConfig::from_env().web_cookie_secure);
        for off in ["false", "0", "no", "off", " FALSE "] {
            unsafe { env::set_var("HFS_UI_LOGIN_COOKIE_SECURE", off) };
            assert!(!AuthConfig::from_env().web_cookie_secure, "{off:?}");
            assert!(AuthConfig::env_value_errors().is_empty(), "{off:?}");
        }
        unsafe { env::set_var("HFS_UI_LOGIN_COOKIE_SECURE", "nope") };
        assert!(AuthConfig::from_env().web_cookie_secure);
        let errors = AuthConfig::env_value_errors();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("HFS_UI_LOGIN_COOKIE_SECURE"),
            "{errors:?}"
        );

        unsafe { env::remove_var("HFS_UI_LOGIN_COOKIE_SECURE") };
        clear_auth_env();
    }

    #[test]
    fn test_default_config() {
        let config = AuthConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.tenant_claim, "tenant_id");
        assert_eq!(config.patient_claim, "patient");
        assert_eq!(config.encounter_claim, "encounter");
        assert_eq!(config.fhir_user_claim, "fhirUser");
        assert_eq!(config.jwks_min_refresh_interval, 10);
        assert_eq!(config.allowed_algorithms.len(), 4);
    }

    fn enabled_config() -> AuthConfig {
        AuthConfig {
            enabled: true,
            jwks_url: Some("https://idp.example.com/jwks".to_string()),
            expected_issuer: Some("https://idp.example.com".to_string()),
            ..AuthConfig::default()
        }
    }

    #[test]
    fn validate_accepts_a_complete_enabled_config() {
        assert!(enabled_config().validate().is_ok());
    }

    /// A disabled config never consults the other fields.
    #[test]
    fn validate_ignores_a_disabled_config() {
        let config = AuthConfig::default();
        assert!(!config.enabled);
        assert!(config.jwks_url.is_none());
        assert!(config.validate().is_ok());
    }

    /// The issuer pins `iss`, which qualifies every per-user identity — an
    /// enabled config without one must not start (#270).
    #[test]
    fn validate_requires_an_issuer_when_enabled() {
        let config = AuthConfig {
            expected_issuer: None,
            ..enabled_config()
        };
        let errors = config.validate().unwrap_err();
        assert!(
            errors.iter().any(|e| e.contains("HFS_AUTH_ISSUER")),
            "expected an issuer error, got {errors:?}"
        );
    }

    /// Zero would let an unknown `kid` fetch per request and the background
    /// refresh retry a failing provider in a tight loop.
    #[test]
    fn validate_rejects_a_zero_refresh_interval() {
        let config = AuthConfig {
            jwks_min_refresh_interval: 0,
            ..enabled_config()
        };
        let errors = config.validate().unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("HFS_AUTH_JWKS_MIN_REFRESH_INTERVAL")),
            "expected an interval error, got {errors:?}"
        );
    }

    /// A blank value is as absent as a missing one.
    #[test]
    fn validate_rejects_whitespace_only_values() {
        let config = AuthConfig {
            expected_issuer: Some("   ".to_string()),
            jwks_url: Some("".to_string()),
            ..enabled_config()
        };
        let errors = config.validate().unwrap_err();
        assert_eq!(errors.len(), 2, "got {errors:?}");
    }

    /// The tenant claim is an isolation boundary: a blank name is refused
    /// rather than matched against a `""` key.
    #[test]
    fn validate_rejects_a_blank_tenant_claim() {
        for blank in ["", "   "] {
            let config = AuthConfig {
                tenant_claim: blank.to_string(),
                ..enabled_config()
            };
            let errors = config.validate().unwrap_err();
            assert_eq!(errors.len(), 1, "got {errors:?}");
            assert!(errors[0].contains("HFS_AUTH_TENANT_CLAIM"), "{errors:?}");
        }
    }

    /// Every problem is reported at once, not just the first.
    #[test]
    fn validate_accumulates_all_errors() {
        let config = AuthConfig {
            enabled: true,
            jwks_url: None,
            expected_issuer: None,
            allowed_algorithms: vec![],
            ..AuthConfig::default()
        };
        let errors = config.validate().unwrap_err();
        assert_eq!(errors.len(), 3, "got {errors:?}");
    }

    /// Audience stays optional by design — an open demo deployment accepts any
    /// token from its issuer. Callers warn rather than refuse.
    #[test]
    fn validate_does_not_require_an_audience() {
        let config = AuthConfig {
            expected_audience: None,
            ..enabled_config()
        };
        assert!(config.validate().is_ok());
    }
}

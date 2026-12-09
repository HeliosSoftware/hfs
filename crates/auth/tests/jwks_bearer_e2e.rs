//! End-to-end validation tests for [`JwksBearerAuthProvider`].
//!
//! These sign real RS256 tokens with a test key, serve the matching JWKS from a
//! `wiremock` server, and drive `authenticate()` — so they pin the *behavior*
//! (which tokens are accepted), not just the shape of the `Validation` struct.
//! A `jsonwebtoken` upgrade that changed claim-validation semantics underneath
//! us would fail these; it would not fail a struct-field assertion.

use std::sync::Arc;

use helios_auth::{
    AuthConfig, AuthProvider, JwksBearerAuthProvider, JwksCache, LaunchContext, SmartPermissions,
};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const KID: &str = "test-key-1";
const AUDIENCE: &str = "hfs-api";
const ISSUER: &str = "https://idp.example.com";

/// RSA public key parameters matching `tests/data/test_rsa_key.pem`.
const JWK_N: &str = "zbeWVBfqrPsdF1phb2EB5hxjz1EMb5WT4MnhMatFnNFquEZIcgXG1DBAUICEZLQM8gRj9kZ83YA1cFhUtkgUx1qMio8YkKweLV6r8RAqnuxrS5Khm4a25M85qB5MhGoCLZgGtla9lJ79mjVN5XBqD7sPL0ENN1GPcnus1I6WF-E-5Uiih-QWsQVlGeUqMH81vTBLemDxvMQv-TiKZP3LHH_T41G1FfyF-rlbkj7WXGkbqG_WvR4FKeRm1X2_RRVw87h2j1lfK4AiUKs4h_DqwqZju3fgOH_0MHj2RKCu0wo0cTx8mQGbLCNSb-sRoWRnWGpGPphI9xVS8znuPB1JYQ";
const JWK_E: &str = "AQAB";

fn now() -> i64 {
    jsonwebtoken::get_current_timestamp() as i64
}

/// Sign `claims` as an RS256 JWT with the test key.
fn sign(claims: &Value) -> String {
    let pem = include_bytes!("data/test_rsa_key.pem");
    let key = EncodingKey::from_rsa_pem(pem).expect("valid test RSA key");
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(KID.to_string());
    encode(&header, claims, &key).expect("token encodes")
}

/// A token that should always be accepted — each test mutates one claim from this.
fn valid_claims() -> Value {
    json!({
        "sub": "user-123",
        "iss": ISSUER,
        "aud": AUDIENCE,
        "exp": now() + 3600,
    })
}

/// The config the tests run under: audience + issuer pinned.
fn audience_config() -> AuthConfig {
    AuthConfig {
        enabled: true,
        expected_audience: Some(AUDIENCE.to_string()),
        expected_issuer: Some(ISSUER.to_string()),
        ..AuthConfig::default()
    }
}

/// Stand up a JWKS endpoint and a provider configured with audience + issuer.
/// Returns the provider and the mock server (which must be kept alive).
async fn provider_with_audience() -> (JwksBearerAuthProvider, MockServer) {
    provider_with_config(audience_config()).await
}

/// Like [`provider_with_audience`], but under a caller-supplied config.
async fn provider_with_config(config: AuthConfig) -> (JwksBearerAuthProvider, MockServer) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/jwks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "keys": [{
                "kty": "RSA",
                "kid": KID,
                "use": "sig",
                "alg": "RS256",
                "n": JWK_N,
                "e": JWK_E,
            }]
        })))
        .mount(&server)
        .await;

    let jwks_cache = Arc::new(JwksCache::new(&format!("{}/jwks", server.uri()), 0));
    jwks_cache.initial_fetch().await.expect("JWKS fetch");

    let provider = JwksBearerAuthProvider::new(jwks_cache, &config);
    (provider, server)
}

async fn authenticate(claims: &Value) -> Result<helios_auth::Principal, helios_auth::AuthError> {
    authenticate_with(audience_config(), claims).await
}

async fn authenticate_with(
    config: AuthConfig,
    claims: &Value,
) -> Result<helios_auth::Principal, helios_auth::AuthError> {
    let (provider, _server) = provider_with_config(config).await;
    provider
        .authenticate(&format!("Bearer {}", sign(claims)))
        .await
}

#[tokio::test]
async fn valid_token_is_accepted() {
    // Guards the tests below: they must fail for their stated reason, not because
    // the harness rejects everything.
    let principal = authenticate(&valid_claims()).await.expect("accepted");
    assert_eq!(principal.subject, "user-123");
    assert_eq!(principal.issuer, ISSUER);
}

#[tokio::test]
async fn token_without_audience_is_rejected() {
    // Regression for #206: `set_audience` alone only rejects a *wrong* audience,
    // so a token omitting `aud` entirely bypassed a configured HFS_AUTH_AUDIENCE.
    let mut claims = valid_claims();
    claims.as_object_mut().unwrap().remove("aud");
    let err = authenticate(&claims).await.expect_err("must be rejected");
    assert!(
        err.to_string().contains("aud"),
        "expected a missing-audience error, got: {err}"
    );
}

#[tokio::test]
async fn token_with_wrong_audience_is_rejected() {
    let mut claims = valid_claims();
    claims["aud"] = json!("some-other-api");
    authenticate(&claims).await.expect_err("must be rejected");
}

#[tokio::test]
async fn token_with_non_string_audience_is_rejected() {
    // A JSON type the `aud` claim cannot deserialize into fails to parse, and a
    // failed parse is indistinguishable from an absent claim to the audience
    // check — so this bypassed audience validation the same way an omitted `aud` did.
    let mut claims = valid_claims();
    claims["aud"] = json!(42);
    authenticate(&claims).await.expect_err("must be rejected");
}

#[tokio::test]
async fn string_tenant_claim_binds_the_principal_to_that_tenant() {
    let mut claims = valid_claims();
    claims["tenant_id"] = json!("acme");
    let principal = authenticate(&claims).await.expect("accepted");
    assert_eq!(principal.tenant_id(), Some("acme"));
}

#[tokio::test]
async fn absent_or_null_tenant_claim_leaves_the_principal_claimless() {
    let principal = authenticate(&valid_claims()).await.expect("accepted");
    assert_eq!(principal.tenant_id(), None);

    let mut claims = valid_claims();
    claims["tenant_id"] = json!(null);
    let principal = authenticate(&claims).await.expect("accepted");
    assert_eq!(principal.tenant_id(), None);
}

/// A tenant claim that is present but empty names no tenant and is refused
/// the same way: an IdP mapper such as `user.tenant || ''` must not land every
/// unassigned user in the default tenant.
#[tokio::test]
async fn token_with_an_empty_tenant_claim_is_rejected() {
    for value in ["", "   "] {
        let mut claims = valid_claims();
        claims["tenant_id"] = json!(value);
        let err = authenticate(&claims)
            .await
            .expect_err(&format!("tenant_id = {value:?} must be rejected"));
        match err {
            helios_auth::AuthError::ValidationError(message) => {
                assert!(
                    message.contains("tenant_id") && message.contains("empty"),
                    "{message}"
                );
            }
            other => panic!("expected a validation error, got {other:?}"),
        }
    }
}

/// A tenant claim that is present with a non-string type is refused, not
/// read as absent: absent means the default tenant, and a token that names a
/// tenant the parser cannot read must not land there.
#[tokio::test]
async fn token_with_a_non_string_tenant_claim_is_rejected() {
    for (value, type_name) in [
        (json!(42), "a number"),
        (json!(true), "a boolean"),
        (json!(["acme"]), "an array"),
        (json!({"id": "acme"}), "an object"),
    ] {
        let mut claims = valid_claims();
        claims["tenant_id"] = value.clone();
        let err = authenticate(&claims)
            .await
            .expect_err(&format!("tenant_id = {value} must be rejected"));
        match err {
            helios_auth::AuthError::ValidationError(message) => {
                assert!(
                    message.contains("tenant_id") && message.contains(type_name),
                    "{message}"
                );
            }
            other => panic!("expected a validation error, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn token_without_issuer_is_rejected() {
    let mut claims = valid_claims();
    claims.as_object_mut().unwrap().remove("iss");
    let err = authenticate(&claims).await.expect_err("must be rejected");
    assert!(
        err.to_string().contains("iss"),
        "expected a missing-issuer error, got: {err}"
    );
}

#[tokio::test]
async fn token_without_subject_is_rejected() {
    // The subject is what audit records and policy decisions are attributed to.
    let mut claims = valid_claims();
    claims.as_object_mut().unwrap().remove("sub");
    let err = authenticate(&claims).await.expect_err("must be rejected");
    assert!(
        err.to_string().contains("sub"),
        "expected a missing-subject error, got: {err}"
    );
}

#[tokio::test]
async fn token_with_empty_subject_is_rejected() {
    // Present-but-empty satisfies the required-claim check, yet yields an
    // anonymous principal — reject it explicitly.
    let mut claims = valid_claims();
    claims["sub"] = json!("");
    authenticate(&claims).await.expect_err("must be rejected");
}

#[tokio::test]
async fn not_yet_valid_token_is_rejected() {
    // `nbf` is not validated by default in jsonwebtoken.
    let mut claims = valid_claims();
    claims["nbf"] = json!(now() + 3600);
    authenticate(&claims).await.expect_err("must be rejected");
}

#[tokio::test]
async fn expired_token_is_rejected() {
    let mut claims = valid_claims();
    claims["exp"] = json!(now() - 3600);
    authenticate(&claims).await.expect_err("must be rejected");
}

#[tokio::test]
async fn token_with_a_bad_signature_is_rejected() {
    // Signature verification must actually be reachable through this path — a
    // claim-validation test suite that passed on unsigned garbage would be worthless.
    let token = sign(&valid_claims());
    let parts: Vec<&str> = token.split('.').collect();
    let tampered = format!("{}.{}.{}", parts[0], parts[1], "bm90LWEtc2lnbmF0dXJl");

    let (provider, _server) = provider_with_audience().await;
    provider
        .authenticate(&format!("Bearer {tampered}"))
        .await
        .expect_err("must be rejected");
}

#[tokio::test]
async fn smart_launch_claims_populate_launch_context() {
    let mut claims = valid_claims();
    claims["patient"] = json!("p1");
    claims["encounter"] = json!("e1");
    claims["fhirUser"] = json!("Practitioner/dr1");

    let principal = authenticate(&claims).await.expect("accepted");
    let ctx = principal.launch_context.as_ref().expect("launch context");
    assert_eq!(
        *ctx,
        LaunchContext {
            patient: Some("p1".to_string()),
            encounter: Some("e1".to_string()),
            fhir_user: Some("Practitioner/dr1".to_string()),
        }
    );
    assert_eq!(ctx.patient_id(), Some("p1"));
    // The claims stay where callers found them before the typed field existed.
    for claim in ["patient", "encounter", "fhirUser"] {
        assert!(
            principal.custom_claims.contains_key(claim),
            "{claim} missing from custom_claims"
        );
    }
}

#[tokio::test]
async fn token_without_launch_claims_has_no_launch_context() {
    let principal = authenticate(&valid_claims()).await.expect("accepted");
    assert!(principal.launch_context.is_none());
}

#[tokio::test]
async fn patient_reference_form_is_kept_and_normalised() {
    let mut claims = valid_claims();
    claims["patient"] = json!("Patient/p1");

    let principal = authenticate(&claims).await.expect("accepted");
    let ctx = principal.launch_context.expect("launch context");
    assert_eq!(ctx.patient.as_deref(), Some("Patient/p1"));
    assert_eq!(ctx.patient_id(), Some("p1"));
}

#[tokio::test]
async fn launch_claim_names_are_configurable() {
    let config = AuthConfig {
        patient_claim: "launch_patient".into(),
        ..audience_config()
    };
    let mut claims = valid_claims();
    claims["launch_patient"] = json!("p9");
    claims["patient"] = json!("p1");

    let principal = authenticate_with(config, &claims).await.expect("accepted");
    let ctx = principal.launch_context.expect("launch context");
    assert_eq!(ctx.patient.as_deref(), Some("p9"));
}

#[tokio::test]
async fn entra_client_credentials_roles_grant_scopes() {
    let mut claims = valid_claims();
    claims["roles"] = json!(["system/*.cruds"]);

    let principal = authenticate(&claims).await.expect("accepted");
    assert!(
        principal
            .scopes
            .is_permitted("Patient", SmartPermissions::CREATE)
    );
    assert!(
        principal
            .scopes
            .grants_operation("bulk-submit", SmartPermissions::CREATE)
    );
}

#[tokio::test]
async fn entra_delegated_scp_string_grants_scopes() {
    let mut claims = valid_claims();
    claims["scp"] = json!("user/Patient.rs openid");

    let principal = authenticate(&claims).await.expect("accepted");
    assert!(
        principal
            .scopes
            .is_permitted("Patient", SmartPermissions::READ)
    );
    assert!(
        !principal
            .scopes
            .is_permitted("Patient", SmartPermissions::CREATE)
    );
}

/// The config with `HFS_AUTH_REQUIRE_TENANT_CLAIM` on.
fn require_tenant_config() -> AuthConfig {
    AuthConfig {
        require_tenant_claim: true,
        ..audience_config()
    }
}

fn assert_missing_tenant_claim(err: helios_auth::AuthError, claim: &str) {
    match err {
        helios_auth::AuthError::ValidationError(message) => {
            assert!(
                message.contains("Missing required tenant claim") && message.contains(claim),
                "{message}"
            );
        }
        other => panic!("expected a validation error, got {other:?}"),
    }
}

/// With the claim required, a user token that carries none (absent or
/// `null`) is refused instead of being left for the default tenant.
#[tokio::test]
async fn required_tenant_claim_refuses_a_claimless_user_token() {
    for scope in [None, Some("openid profile"), Some("user/*.cruds")] {
        let mut claims = valid_claims();
        if let Some(scope) = scope {
            claims["scope"] = json!(scope);
        }
        let err = authenticate_with(require_tenant_config(), &claims)
            .await
            .expect_err(&format!("scope {scope:?} without a claim must be rejected"));
        assert_missing_tenant_claim(err, "tenant_id");

        claims["tenant_id"] = json!(null);
        let err = authenticate_with(require_tenant_config(), &claims)
            .await
            .expect_err(&format!(
                "scope {scope:?} with a null claim must be rejected"
            ));
        assert_missing_tenant_claim(err, "tenant_id");
    }
}

/// The refusal names the configured claim, not the default one.
#[tokio::test]
async fn required_tenant_claim_refusal_names_the_configured_claim() {
    let config = AuthConfig {
        tenant_claim: "org".to_string(),
        ..require_tenant_config()
    };
    let mut claims = valid_claims();
    claims["tenant_id"] = json!("acme");
    let err = authenticate_with(config, &claims)
        .await
        .expect_err("a token without the configured claim must be rejected");
    assert_missing_tenant_claim(err, "org");
}

/// An empty claim is refused whether or not the claim is required.
#[tokio::test]
async fn required_tenant_claim_refuses_an_empty_claim() {
    let mut claims = valid_claims();
    claims["tenant_id"] = json!("");
    claims["scope"] = json!("system/*.cruds");
    authenticate_with(require_tenant_config(), &claims)
        .await
        .expect_err("an empty claim must be rejected");
}

#[tokio::test]
async fn required_tenant_claim_accepts_a_token_that_carries_one() {
    let mut claims = valid_claims();
    claims["tenant_id"] = json!("acme");
    claims["scope"] = json!("user/*.cruds");
    let principal = authenticate_with(require_tenant_config(), &claims)
        .await
        .expect("accepted");
    assert_eq!(principal.tenant_id(), Some("acme"));
}

/// A backend-service token (every scope a `system/` scope) stays claimless.
#[tokio::test]
async fn required_tenant_claim_exempts_a_system_only_token() {
    for scope in [
        "system/SearchParameter.rs system/CompartmentDefinition.rs",
        "system/*.cruds",
        "system/bulk-submit",
    ] {
        let mut claims = valid_claims();
        claims["scope"] = json!(scope);
        let principal = authenticate_with(require_tenant_config(), &claims)
            .await
            .unwrap_or_else(|err| panic!("{scope} must be accepted: {err}"));
        assert_eq!(principal.tenant_id(), None);
    }

    let mut claims = valid_claims();
    claims["roles"] = json!(["system/*.cruds"]);
    authenticate_with(require_tenant_config(), &claims)
        .await
        .expect("a system App Role is a system scope");
}

/// A `system/` scope next to a `user/` or `patient/` scope does not exempt.
#[tokio::test]
async fn required_tenant_claim_does_not_exempt_a_mixed_scope_token() {
    for scope in ["system/*.cruds user/Patient.r", "system/*.rs patient/*.rs"] {
        let mut claims = valid_claims();
        claims["scope"] = json!(scope);
        let err = authenticate_with(require_tenant_config(), &claims)
            .await
            .expect_err(&format!("{scope} must be rejected"));
        assert_missing_tenant_claim(err, "tenant_id");
    }
}

/// With the setting off, a claimless user token is still accepted.
#[tokio::test]
async fn tenant_claim_is_not_required_by_default() {
    let mut claims = valid_claims();
    claims["scope"] = json!("user/*.cruds");
    let principal = authenticate(&claims).await.expect("accepted");
    assert_eq!(principal.tenant_id(), None);
}

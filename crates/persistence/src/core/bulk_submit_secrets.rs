//! Encryption at rest for the fetch credentials a `$bulk-submit` kick-off
//! hands over (GHSA-g93p-8hm6-4f25).
//!
//! A kick-off may carry `fileRequestHeader` parts (for example an
//! `Authorization` bearer for the Data Provider's file server) and a
//! `fileEncryptionKey` (which may be the raw content-encryption key of the
//! submitted files). The worker needs both later, possibly on another
//! instance, so they are stored with the manifest. They used to be stored as
//! plain JSON, which made every read of the job store a read of every tenant's
//! provider credentials.
//!
//! Every backend now stores them through [`seal_fetch_secrets`] and reads them
//! back through [`open_fetch_secrets`]:
//!
//! - AES-256-GCM under a server key that is never written to the job store
//!   ([`SECRETS_KEY_ENV`]).
//! - Each value is bound, as associated data, to the tenant, submitter,
//!   submission, manifest and field it was sealed for, so a sealed value
//!   copied onto another manifest does not open there.
//! - A backend drops both values when the manifest reaches a terminal state:
//!   nothing fetches for a manifest after that.
//!
//! With no key configured the process seals under a random key it keeps in
//! memory only. The credentials are then still never stored in the clear, but
//! a manifest that outlives the process, or is claimed by another instance,
//! cannot be opened and fails with [`FETCH_SECRETS_UNREADABLE`].

use std::sync::OnceLock;

use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The environment variable that carries the server key.
pub const SECRETS_KEY_ENV: &str = "HFS_BULK_SUBMIT_SECRETS_KEY";

/// The fewest characters accepted as key material: a base64 encoding of 24
/// random bytes. `openssl rand -base64 32` gives 44.
pub const MIN_KEY_MATERIAL_CHARS: usize = 32;

/// What a manifest is failed with when its stored fetch credentials cannot be
/// opened. Shown to the submitter, so it names no key or setting; the cause is
/// in the server log.
pub const FETCH_SECRETS_UNREADABLE: &str = "the file request headers or file encryption key stored for this manifest can no longer be read by the server; submit the manifest again";

/// Marks a sealed value, and names the format it was sealed in.
const SEALED_PREFIX: &str = "hfs-sealed:v1:";

/// Separates this use of the key material from any other.
const KEY_DERIVATION_LABEL: &[u8] = b"helios-hfs bulk-submit fetch secrets v1\0";

const NONCE_LEN: usize = 12;

const HEADERS_FIELD: &str = "file_request_headers";
const ENCRYPTION_KEY_FIELD: &str = "file_encryption_key";

/// The manifest a fetch credential belongs to. A sealed value opens only for
/// the scope it was sealed with.
#[derive(Debug, Clone, Copy)]
pub struct FetchSecretScope<'a> {
    /// The tenant that owns the submission.
    pub tenant: &'a str,
    /// The submission's submitter.
    pub submitter: &'a str,
    /// The submission ID.
    pub submission_id: &'a str,
    /// The manifest ID.
    pub manifest_id: &'a str,
}

impl FetchSecretScope<'_> {
    /// Length-prefixed, so no choice of ids makes two scopes encode alike.
    fn associated_data(&self, field: &str) -> Vec<u8> {
        let mut out = Vec::new();
        for part in [
            field,
            self.tenant,
            self.submitter,
            self.submission_id,
            self.manifest_id,
        ] {
            out.extend_from_slice(&(part.len() as u64).to_be_bytes());
            out.extend_from_slice(part.as_bytes());
        }
        out
    }
}

/// The server key the fetch credentials are sealed under.
pub struct SecretsKey {
    key: [u8; 32],
    cipher: Aes256Gcm,
}

impl std::fmt::Debug for SecretsKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretsKey([redacted])")
    }
}

impl SecretsKey {
    fn from_bytes(key: [u8; 32]) -> Self {
        Self {
            cipher: Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key)),
            key,
        }
    }

    /// Derives the key from configured material: any high-entropy secret of at
    /// least [`MIN_KEY_MATERIAL_CHARS`] characters, for example the output of
    /// `openssl rand -base64 32`. Surrounding whitespace is ignored.
    pub fn from_material(material: &str) -> Result<Self, String> {
        let material = material.trim();
        if material.chars().count() < MIN_KEY_MATERIAL_CHARS {
            return Err(format!(
                "must be at least {MIN_KEY_MATERIAL_CHARS} characters of random key material (for example the output of `openssl rand -base64 32`)"
            ));
        }
        let mut hasher = Sha256::new();
        hasher.update(KEY_DERIVATION_LABEL);
        hasher.update(material.as_bytes());
        Ok(Self::from_bytes(hasher.finalize().into()))
    }

    /// A fresh random key, held by this process only.
    pub fn random() -> Self {
        Self::from_bytes(Aes256Gcm::generate_key(OsRng).into())
    }

    fn seal(&self, aad: &[u8], plaintext: &[u8]) -> Result<String, String> {
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let ciphertext = self
            .cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: plaintext,
                    aad,
                },
            )
            .map_err(|_| "encryption failed".to_string())?;
        let mut blob = Vec::with_capacity(NONCE_LEN + ciphertext.len());
        blob.extend_from_slice(&nonce);
        blob.extend_from_slice(&ciphertext);
        Ok(format!("{SEALED_PREFIX}{}", URL_SAFE_NO_PAD.encode(blob)))
    }

    /// Opens the part of a stored value after [`SEALED_PREFIX`].
    fn open(&self, aad: &[u8], encoded: &str) -> Result<Vec<u8>, String> {
        let blob = URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|_| "the sealed value is not valid base64url".to_string())?;
        if blob.len() < NONCE_LEN {
            return Err("the sealed value is truncated".to_string());
        }
        let (nonce, ciphertext) = blob.split_at(NONCE_LEN);
        self.cipher
            .decrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: ciphertext,
                    aad,
                },
            )
            .map_err(|_| {
                format!(
                    "it was sealed under another key or for another manifest (every instance must share one {SECRETS_KEY_ENV}, unchanged across restarts)"
                )
            })
    }

    /// Seals a manifest's fetch credentials for storage. An empty header list
    /// and an absent key are stored as nothing at all.
    pub fn seal_fetch_secrets(
        &self,
        scope: &FetchSecretScope<'_>,
        file_request_headers: &[(String, String)],
        file_encryption_key: Option<&Value>,
    ) -> Result<SealedFetchSecrets, String> {
        let headers = if file_request_headers.is_empty() {
            None
        } else {
            let json = serde_json::to_vec(file_request_headers)
                .map_err(|e| format!("encode file request headers: {e}"))?;
            Some(self.seal(&scope.associated_data(HEADERS_FIELD), &json)?)
        };
        let encryption_key = match file_encryption_key {
            None => None,
            Some(value) => {
                let json = serde_json::to_vec(value)
                    .map_err(|e| format!("encode file encryption key: {e}"))?;
                Some(self.seal(&scope.associated_data(ENCRYPTION_KEY_FIELD), &json)?)
            }
        };
        Ok(SealedFetchSecrets {
            file_request_headers: headers,
            file_encryption_key: encryption_key,
        })
    }

    /// Opens a manifest's stored fetch credentials.
    ///
    /// A value without the sealed marker is plain JSON written before sealing
    /// existed; it is read as it is, so a manifest in flight across the
    /// upgrade still finishes. A value that cannot be opened or parsed is
    /// logged and reported in [`OpenedFetchSecrets::error`], with nothing
    /// returned for either field: fetching with half the credentials would
    /// fail in a less clear way.
    pub fn open_fetch_secrets(
        &self,
        scope: &FetchSecretScope<'_>,
        file_request_headers: Option<&str>,
        file_encryption_key: Option<&str>,
    ) -> OpenedFetchSecrets {
        let headers =
            self.open_field::<Vec<(String, String)>>(scope, HEADERS_FIELD, file_request_headers);
        let key = self.open_field::<Value>(scope, ENCRYPTION_KEY_FIELD, file_encryption_key);
        match (headers, key) {
            (Ok(headers), Ok(key)) => OpenedFetchSecrets {
                file_request_headers: headers.unwrap_or_default(),
                // A stored JSON `null` is no key.
                file_encryption_key: key.filter(|value| !value.is_null()),
                error: None,
            },
            (headers, key) => {
                for (field, error) in [
                    (HEADERS_FIELD, headers.err()),
                    (ENCRYPTION_KEY_FIELD, key.err()),
                ] {
                    if let Some(error) = error {
                        tracing::error!(
                            tenant = scope.tenant,
                            submitter = scope.submitter,
                            submission = scope.submission_id,
                            manifest = scope.manifest_id,
                            field,
                            error = %error,
                            "bulk-submit: a manifest's stored fetch credential cannot be read; the manifest will fail"
                        );
                    }
                }
                OpenedFetchSecrets {
                    file_request_headers: Vec::new(),
                    file_encryption_key: None,
                    error: Some(FETCH_SECRETS_UNREADABLE.to_string()),
                }
            }
        }
    }

    fn open_field<T: serde::de::DeserializeOwned>(
        &self,
        scope: &FetchSecretScope<'_>,
        field: &str,
        stored: Option<&str>,
    ) -> Result<Option<T>, String> {
        let Some(stored) = stored else {
            return Ok(None);
        };
        let json = match stored.strip_prefix(SEALED_PREFIX) {
            Some(encoded) => self.open(&scope.associated_data(field), encoded)?,
            None => stored.as_bytes().to_vec(),
        };
        // The parse error is not echoed: it can quote the value.
        serde_json::from_slice(&json)
            .map(Some)
            .map_err(|_| "the stored value is not the JSON it should be".to_string())
    }
}

/// A manifest's fetch credentials as they are stored.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SealedFetchSecrets {
    /// The sealed `fileRequestHeader` list, or `None` when there is none.
    pub file_request_headers: Option<String>,
    /// The sealed `fileEncryptionKey`, or `None` when there is none.
    pub file_encryption_key: Option<String>,
}

/// A manifest's fetch credentials as the worker uses them.
#[derive(Clone, Default)]
pub struct OpenedFetchSecrets {
    /// The `fileRequestHeader` list.
    pub file_request_headers: Vec<(String, String)>,
    /// The `fileEncryptionKey`, if any.
    pub file_encryption_key: Option<Value>,
    /// Set when a stored value could not be read; the manifest must fail with
    /// this text instead of being fetched.
    pub error: Option<String>,
}

/// Whether a stored value is sealed, as opposed to plain JSON written before
/// sealing existed.
pub fn is_sealed(stored: &str) -> bool {
    stored.starts_with(SEALED_PREFIX)
}

static PROCESS_KEY: OnceLock<SecretsKey> = OnceLock::new();

/// Installs the server key from the configured material, once, before any
/// manifest is stored or claimed. Returns an error for unusable material, or
/// when the process already seals under a different key.
///
/// `None` installs nothing: the process then seals under a random in-memory
/// key from its first use (see the module docs for what that costs).
pub fn configure(material: Option<&str>) -> Result<(), String> {
    let Some(material) = material.filter(|m| !m.trim().is_empty()) else {
        return Ok(());
    };
    let key = SecretsKey::from_material(material)?;
    let wanted = key.key;
    if PROCESS_KEY.get_or_init(|| key).key == wanted {
        Ok(())
    } else {
        Err("a different key is already in use by this process".to_string())
    }
}

/// The key this process seals under.
pub fn process_key() -> &'static SecretsKey {
    PROCESS_KEY.get_or_init(|| {
        tracing::warn!(
            "{SECRETS_KEY_ENV} is not set: $bulk-submit file request headers and file encryption keys are sealed under a key this process keeps in memory only. A manifest that carries either and is still unfinished at a restart, or is claimed by another instance, will fail. Set {SECRETS_KEY_ENV} to the same random value on every instance."
        );
        SecretsKey::random()
    })
}

/// [`SecretsKey::seal_fetch_secrets`] under the process key.
pub fn seal_fetch_secrets(
    scope: &FetchSecretScope<'_>,
    file_request_headers: &[(String, String)],
    file_encryption_key: Option<&Value>,
) -> Result<SealedFetchSecrets, String> {
    process_key().seal_fetch_secrets(scope, file_request_headers, file_encryption_key)
}

/// [`SecretsKey::open_fetch_secrets`] under the process key.
pub fn open_fetch_secrets(
    scope: &FetchSecretScope<'_>,
    file_request_headers: Option<&str>,
    file_encryption_key: Option<&str>,
) -> OpenedFetchSecrets {
    process_key().open_fetch_secrets(scope, file_request_headers, file_encryption_key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const MATERIAL: &str = "0123456789abcdef0123456789abcdef0123456789ab";

    fn scope() -> FetchSecretScope<'static> {
        FetchSecretScope {
            tenant: "tenant-a",
            submitter: "sys|sub",
            submission_id: "submission-1",
            manifest_id: "manifest-1",
        }
    }

    fn headers() -> Vec<(String, String)> {
        vec![(
            "Authorization".to_string(),
            "Bearer provider-secret-token".to_string(),
        )]
    }

    fn file_key() -> Value {
        json!({"kty": "oct", "k": "c2VjcmV0LWNlay1ieXRlcw"})
    }

    #[test]
    fn sealed_values_round_trip_and_hide_the_plaintext() {
        let key = SecretsKey::from_material(MATERIAL).unwrap();
        let sealed = key
            .seal_fetch_secrets(&scope(), &headers(), Some(&file_key()))
            .unwrap();
        let stored_headers = sealed.file_request_headers.clone().unwrap();
        let stored_key = sealed.file_encryption_key.clone().unwrap();
        assert!(is_sealed(&stored_headers) && is_sealed(&stored_key));
        for stored in [&stored_headers, &stored_key] {
            assert!(!stored.contains("provider-secret-token"));
            assert!(!stored.contains("Authorization"));
            assert!(!stored.contains("c2VjcmV0LWNlay1ieXRlcw"));
        }

        let opened = key.open_fetch_secrets(&scope(), Some(&stored_headers), Some(&stored_key));
        assert_eq!(opened.error, None);
        assert_eq!(opened.file_request_headers, headers());
        assert_eq!(opened.file_encryption_key, Some(file_key()));
    }

    #[test]
    fn the_same_material_gives_the_same_key_on_another_instance() {
        let sealed = SecretsKey::from_material(MATERIAL)
            .unwrap()
            .seal_fetch_secrets(&scope(), &headers(), None)
            .unwrap();
        let opened = SecretsKey::from_material(&format!("  {MATERIAL}\n"))
            .unwrap()
            .open_fetch_secrets(&scope(), sealed.file_request_headers.as_deref(), None);
        assert_eq!(opened.error, None);
        assert_eq!(opened.file_request_headers, headers());
    }

    #[test]
    fn sealing_twice_gives_different_ciphertexts() {
        let key = SecretsKey::random();
        let a = key.seal_fetch_secrets(&scope(), &headers(), None).unwrap();
        let b = key.seal_fetch_secrets(&scope(), &headers(), None).unwrap();
        assert_ne!(a.file_request_headers, b.file_request_headers);
    }

    #[test]
    fn nothing_is_stored_for_no_credentials() {
        let key = SecretsKey::random();
        let sealed = key.seal_fetch_secrets(&scope(), &[], None).unwrap();
        assert!(sealed.file_request_headers.is_none() && sealed.file_encryption_key.is_none());
        let opened = key.open_fetch_secrets(&scope(), None, None);
        assert_eq!(opened.error, None);
        assert!(opened.file_request_headers.is_empty() && opened.file_encryption_key.is_none());
    }

    #[test]
    fn another_key_cannot_open_and_the_manifest_is_marked_unreadable() {
        let sealed = SecretsKey::random()
            .seal_fetch_secrets(&scope(), &headers(), Some(&file_key()))
            .unwrap();
        let opened = SecretsKey::random().open_fetch_secrets(
            &scope(),
            sealed.file_request_headers.as_deref(),
            sealed.file_encryption_key.as_deref(),
        );
        assert_eq!(opened.error.as_deref(), Some(FETCH_SECRETS_UNREADABLE));
        assert!(opened.file_request_headers.is_empty() && opened.file_encryption_key.is_none());
    }

    #[test]
    fn a_sealed_value_does_not_open_for_another_manifest_tenant_or_field() {
        let key = SecretsKey::random();
        let sealed = key
            .seal_fetch_secrets(&scope(), &headers(), Some(&file_key()))
            .unwrap();
        let stored_headers = sealed.file_request_headers.as_deref();
        let stored_key = sealed.file_encryption_key.as_deref();

        let other_tenant = FetchSecretScope {
            tenant: "tenant-b",
            ..scope()
        };
        let other_manifest = FetchSecretScope {
            manifest_id: "manifest-2",
            ..scope()
        };
        // The same bytes split differently between two ids.
        let shifted = FetchSecretScope {
            submitter: "sys|subsubmission",
            submission_id: "-1",
            ..scope()
        };
        for other in [other_tenant, other_manifest, shifted] {
            assert!(
                key.open_fetch_secrets(&other, stored_headers, None)
                    .error
                    .is_some(),
                "{other:?}"
            );
        }
        // The sealed headers do not open as the key.
        assert!(
            key.open_fetch_secrets(&scope(), None, stored_headers)
                .error
                .is_some()
        );
        assert!(
            key.open_fetch_secrets(&scope(), stored_headers, stored_key)
                .error
                .is_none()
        );
    }

    #[test]
    fn a_tampered_value_does_not_open() {
        let key = SecretsKey::random();
        let sealed = key.seal_fetch_secrets(&scope(), &headers(), None).unwrap();
        let mut stored = sealed.file_request_headers.unwrap();
        let last = stored.pop().unwrap();
        stored.push(if last == 'A' { 'B' } else { 'A' });
        assert!(
            key.open_fetch_secrets(&scope(), Some(&stored), None)
                .error
                .is_some()
        );
        assert!(
            key.open_fetch_secrets(&scope(), Some("hfs-sealed:v1:AAAA"), None)
                .error
                .is_some()
        );
    }

    #[test]
    fn plain_json_written_before_sealing_is_still_read() {
        let key = SecretsKey::random();
        let opened = key.open_fetch_secrets(
            &scope(),
            Some(r#"[["Authorization","Bearer old"]]"#),
            Some(r#"{"kty":"oct","k":"b2xk"}"#),
        );
        assert_eq!(opened.error, None);
        assert_eq!(
            opened.file_request_headers,
            vec![("Authorization".to_string(), "Bearer old".to_string())]
        );
        assert_eq!(
            opened.file_encryption_key,
            Some(json!({"kty": "oct", "k": "b2xk"}))
        );
        // The empty list and JSON null the backends used to write.
        let opened = key.open_fetch_secrets(&scope(), Some("[]"), Some("null"));
        assert_eq!(opened.error, None);
        assert!(opened.file_request_headers.is_empty() && opened.file_encryption_key.is_none());
    }

    #[test]
    fn malformed_plain_json_marks_the_manifest_unreadable() {
        let opened = SecretsKey::random().open_fetch_secrets(&scope(), Some("{not json"), None);
        assert_eq!(opened.error.as_deref(), Some(FETCH_SECRETS_UNREADABLE));
    }

    #[test]
    fn short_key_material_is_refused() {
        assert!(SecretsKey::from_material("too-short").is_err());
        assert!(SecretsKey::from_material(&" ".repeat(64)).is_err());
        assert!(SecretsKey::from_material(MATERIAL).is_ok());
    }

    #[test]
    fn the_key_is_not_printed() {
        let key = SecretsKey::from_material(MATERIAL).unwrap();
        assert_eq!(format!("{key:?}"), "SecretsKey([redacted])");
    }
}

//! TLS for PostgreSQL connections (#2746).
//!
//! Shared by the HFS PostgreSQL backend and the HTS terminology server so both
//! read the libpq connection parameters the same way and build the same
//! connector:
//!
//! | `sslmode`     | Encryption                         | Server certificate                    |
//! |---------------|------------------------------------|---------------------------------------|
//! | `disable`     | never                              | —                                     |
//! | `allow`       | when the server offers it          | not verified                          |
//! | `prefer`      | when the server offers it          | not verified                          |
//! | `require`     | always                             | not verified, unless `sslrootcert` is set (then as `verify-ca`) |
//! | `verify-ca`   | always                             | chain to a trusted root               |
//! | `verify-full` | always                             | chain to a trusted root and host name |
//!
//! These are libpq's meanings, with one difference: `allow` tries TLS first
//! (libpq tries cleartext first), because the driver cannot start in cleartext
//! and upgrade. The result is never weaker than libpq's.
//!
//! The trusted roots are `sslrootcert`: a PEM file, or `system` for the
//! platform's store. Unset, the verify modes use the platform's store (libpq
//! reads `~/.postgresql/root.crt` instead). `sslcert` and `sslkey` give a client
//! certificate for `cert` authentication.
//!
//! When the server presents a certificate, tokio-postgres also uses SCRAM
//! channel binding where the server supports it, so even `require` without
//! verification ties the password exchange to the TLS session.
//!
//! `channel_binding` says whether that is optional:
//!
//! | `channel_binding` | SCRAM channel binding                                  |
//! |-------------------|--------------------------------------------------------|
//! | `disable`         | never                                                  |
//! | `prefer`          | when the server offers it                              |
//! | `require`         | always; any other authentication fails the connection  |
//!
//! With `require`, a server (or something in the path posing as one) that
//! does not prove knowledge of the password over this very TLS session is
//! refused, so `sslmode=require` resists interception without a CA file.
//!
//! The other libpq TLS parameters:
//!
//! | Parameter                  | Here                                          |
//! |----------------------------|-----------------------------------------------|
//! | `sslcrl`                   | a PEM file of revocation lists; needs a mode that verifies the certificate |
//! | `sslnegotiation`           | `postgres` or `direct`                        |
//! | `ssl_min_protocol_version` | `TLSv1` to `TLSv1.3`; never below TLS 1.2     |
//! | `ssl_max_protocol_version` | `TLSv1.2` or `TLSv1.3`                        |
//! | any other `ssl*` parameter | refused (`sslpassword`, `sslcrldir`, ...)     |
//!
//! With `sslcrl`, every certificate of the chain except the trusted root needs
//! a current list from its issuer, as in libpq: a certificate that is revoked,
//! or that no list covers, or a list past its next update, fails the
//! connection. The file is read when the connector is built.
//!
//! On Unix a `sslkey` file that its group or others can use is refused, by
//! libpq's rule. libpq's `~/.postgresql/*` default files and `PG*` environment
//! variables are not read.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::{Error as PemError, PemObject};
use rustls::pki_types::{
    CertificateDer, CertificateRevocationListDer, PrivateKeyDer, ServerName, UnixTime,
};
use rustls::server::ParsedCertificate;
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme,
    SupportedProtocolVersion,
};
use serde::{Deserialize, Serialize};
use tokio_postgres_rustls::MakeRustlsConnect;

/// The TLS connector type the PostgreSQL pools are built with.
pub type PostgresTlsConnector = MakeRustlsConnect;

/// SSL mode for PostgreSQL connections, named as libpq names them.
///
/// Declared from weakest to strongest, so `Ord` ranks them: a configured
/// minimum is applied with `max` (see `HFS_PG_SSL_MODE`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "kebab-case")]
pub enum PostgresSslMode {
    /// Never encrypt.
    Disable,
    /// Encrypt when the server offers TLS; certificate not verified. Tried
    /// TLS-first, unlike libpq, which tries cleartext first.
    Allow,
    /// Encrypt when the server offers TLS; certificate not verified.
    #[default]
    Prefer,
    /// Always encrypt; certificate not verified unless `sslrootcert` is set.
    Require,
    /// Always encrypt; certificate must chain to a trusted root.
    VerifyCa,
    /// Always encrypt; certificate must chain to a trusted root and name the host.
    VerifyFull,
}

impl PostgresSslMode {
    /// Every mode, weakest first; the spelling list in error messages.
    pub const ALL: [Self; 6] = [
        Self::Disable,
        Self::Allow,
        Self::Prefer,
        Self::Require,
        Self::VerifyCa,
        Self::VerifyFull,
    ];

    /// Parses a libpq `sslmode` value (case-insensitive); `None` for anything else.
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        Self::ALL
            .into_iter()
            .find(|mode| mode.as_str().eq_ignore_ascii_case(value))
    }

    /// The libpq spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Allow => "allow",
            Self::Prefer => "prefer",
            Self::Require => "require",
            Self::VerifyCa => "verify-ca",
            Self::VerifyFull => "verify-full",
        }
    }

    /// Whether the mode refuses a cleartext connection.
    pub fn wants_tls(self) -> bool {
        self >= Self::Require
    }

    /// The driver's mode: it knows only disable / prefer / require; the
    /// certificate checks live in the connector.
    pub fn driver_mode(self) -> deadpool_postgres::SslMode {
        match self {
            Self::Disable => deadpool_postgres::SslMode::Disable,
            Self::Allow | Self::Prefer => deadpool_postgres::SslMode::Prefer,
            Self::Require | Self::VerifyCa | Self::VerifyFull => {
                deadpool_postgres::SslMode::Require
            }
        }
    }

    /// `"disable, allow, prefer, require, verify-ca, verify-full"`.
    pub fn spellings() -> String {
        Self::ALL.map(Self::as_str).join(", ")
    }
}

/// SCRAM channel binding for PostgreSQL connections (`channel_binding`), named
/// as libpq names the modes.
///
/// Declared from weakest to strongest, so `Ord` ranks them: a configured
/// minimum is applied with `max` (see `HFS_PG_CHANNEL_BINDING`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "kebab-case")]
pub enum PostgresChannelBinding {
    /// Never bind the password exchange to the TLS session.
    Disable,
    /// Bind it when the server offers SCRAM-SHA-256-PLUS.
    #[default]
    Prefer,
    /// Refuse a connection that was not authenticated with SCRAM-SHA-256-PLUS.
    Require,
}

impl PostgresChannelBinding {
    /// Every mode, weakest first; the spelling list in error messages.
    pub const ALL: [Self; 3] = [Self::Disable, Self::Prefer, Self::Require];

    /// Parses a libpq `channel_binding` value (case-insensitive); `None` for
    /// anything else.
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        Self::ALL
            .into_iter()
            .find(|mode| mode.as_str().eq_ignore_ascii_case(value))
    }

    /// The libpq spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Prefer => "prefer",
            Self::Require => "require",
        }
    }

    /// The driver's mode.
    pub fn driver_mode(self) -> tokio_postgres::config::ChannelBinding {
        match self {
            Self::Disable => tokio_postgres::config::ChannelBinding::Disable,
            Self::Prefer => tokio_postgres::config::ChannelBinding::Prefer,
            Self::Require => tokio_postgres::config::ChannelBinding::Require,
        }
    }

    /// `"disable, prefer, require"`.
    pub fn spellings() -> String {
        Self::ALL.map(Self::as_str).join(", ")
    }
}

/// How the TLS handshake starts (`sslnegotiation`), named as libpq names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum PostgresSslNegotiation {
    /// Ask the server for TLS over the PostgreSQL protocol first.
    #[default]
    Postgres,
    /// Start with the TLS handshake (PostgreSQL 17 and later).
    Direct,
}

impl PostgresSslNegotiation {
    /// Every value; the spelling list in error messages.
    pub const ALL: [Self; 2] = [Self::Postgres, Self::Direct];

    /// Parses a libpq `sslnegotiation` value (case-insensitive); `None` for
    /// anything else.
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        Self::ALL
            .into_iter()
            .find(|negotiation| negotiation.as_str().eq_ignore_ascii_case(value))
    }

    /// The libpq spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Direct => "direct",
        }
    }

    /// The driver's value.
    pub fn driver_negotiation(self) -> tokio_postgres::config::SslNegotiation {
        match self {
            Self::Postgres => tokio_postgres::config::SslNegotiation::Postgres,
            Self::Direct => tokio_postgres::config::SslNegotiation::Direct,
        }
    }

    /// `"postgres, direct"`.
    pub fn spellings() -> String {
        Self::ALL.map(Self::as_str).join(", ")
    }
}

/// A TLS version, as `ssl_min_protocol_version` and `ssl_max_protocol_version`
/// name it. Declared from oldest to newest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PostgresTlsVersion {
    /// TLS 1.0.
    #[serde(rename = "TLSv1")]
    Tls10,
    /// TLS 1.1.
    #[serde(rename = "TLSv1.1")]
    Tls11,
    /// TLS 1.2.
    #[serde(rename = "TLSv1.2")]
    Tls12,
    /// TLS 1.3.
    #[serde(rename = "TLSv1.3")]
    Tls13,
}

impl PostgresTlsVersion {
    /// Every version, oldest first; the spelling list in error messages.
    pub const ALL: [Self; 4] = [Self::Tls10, Self::Tls11, Self::Tls12, Self::Tls13];

    /// Parses a libpq protocol version (case-insensitive); `None` for anything
    /// else.
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        Self::ALL
            .into_iter()
            .find(|version| version.as_str().eq_ignore_ascii_case(value))
    }

    /// The libpq spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tls10 => "TLSv1",
            Self::Tls11 => "TLSv1.1",
            Self::Tls12 => "TLSv1.2",
            Self::Tls13 => "TLSv1.3",
        }
    }

    /// `"TLSv1, TLSv1.1, TLSv1.2, TLSv1.3"`.
    pub fn spellings() -> String {
        Self::ALL.map(Self::as_str).join(", ")
    }
}

/// How much of the server's certificate is checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CertVerification {
    /// Not checked (or no TLS at all).
    None,
    /// Must chain to a trusted root; the host name is not checked.
    Ca,
    /// Must chain to a trusted root and name the host.
    Full,
}

impl CertVerification {
    /// Log spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Ca => "ca",
            Self::Full => "full",
        }
    }
}

/// The `sslrootcert` value naming the platform's trust store (libpq 16).
pub const SYSTEM_ROOT_CERT: &str = "system";

/// The libpq TLS parameters of one connection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostgresTlsSettings {
    /// `sslmode`.
    #[serde(default)]
    pub mode: PostgresSslMode,
    /// `sslrootcert`: a PEM file of trusted roots, or `system`.
    #[serde(default)]
    pub root_cert: Option<String>,
    /// `sslcert`: the client certificate (PEM), with `key`.
    #[serde(default)]
    pub cert: Option<PathBuf>,
    /// `sslkey`: the client certificate's private key (PEM), with `cert`.
    #[serde(default)]
    pub key: Option<PathBuf>,
    /// `channel_binding`.
    #[serde(default)]
    pub channel_binding: PostgresChannelBinding,
    /// `sslcrl`: a PEM file of certificate revocation lists.
    #[serde(default)]
    pub crl: Option<PathBuf>,
    /// `sslnegotiation`.
    #[serde(default)]
    pub negotiation: PostgresSslNegotiation,
    /// `ssl_min_protocol_version`.
    #[serde(default)]
    pub min_protocol_version: Option<PostgresTlsVersion>,
    /// `ssl_max_protocol_version`.
    #[serde(default)]
    pub max_protocol_version: Option<PostgresTlsVersion>,
}

/// The driver's message when `channel_binding=require` was not met.
const NO_CHANNEL_BINDING: &str = "server did not use channel binding";

impl PostgresTlsSettings {
    /// The driver configuration of `config`, with this `channel_binding` and
    /// `sslnegotiation`. `deadpool_postgres::Config::get_pg_config` alone leaves
    /// the driver's default `channel_binding` (`prefer`), since it does not pass
    /// its own field on, and it has no field for `sslnegotiation`. Every
    /// connection, pooled or not, is opened from this.
    pub fn driver_config(
        &self,
        config: &deadpool_postgres::Config,
    ) -> Result<tokio_postgres::Config, deadpool_postgres::ConfigError> {
        let mut pg_config = config.get_pg_config()?;
        pg_config.channel_binding(self.channel_binding.driver_mode());
        pg_config.ssl_negotiation(self.negotiation.driver_negotiation());
        Ok(pg_config)
    }

    /// A pool builder for `config` that connects through `connector` with
    /// this `channel_binding` (see [`Self::driver_config`]).
    pub fn pool_builder(
        &self,
        config: &deadpool_postgres::Config,
        connector: PostgresTlsConnector,
    ) -> Result<deadpool_postgres::PoolBuilder, deadpool_postgres::ConfigError> {
        let manager = deadpool_postgres::Manager::from_config(
            self.driver_config(config)?,
            connector,
            config.get_manager_config(),
        );
        Ok(deadpool_postgres::Pool::builder(manager).config(config.get_pool_config()))
    }

    /// `error` (a connection failure, with its causes), followed by what
    /// `channel_binding=require` needs from the server when that is why the
    /// connection was refused.
    pub fn explain_connection_error(&self, error: String) -> String {
        if self.channel_binding != PostgresChannelBinding::Require
            || !error.contains(NO_CHANNEL_BINDING)
        {
            return error;
        }
        format!(
            "{error}: channel_binding=require needs a TLS connection (sslmode={}) and SCRAM \
             password authentication with SCRAM-SHA-256-PLUS; the server answered with another \
             method (trust, md5, password, cert, ...) or did not offer channel binding",
            self.mode.as_str()
        )
    }

    /// How much of the server certificate the connector checks.
    pub fn verification(&self) -> CertVerification {
        match self.mode {
            PostgresSslMode::Disable | PostgresSslMode::Allow | PostgresSslMode::Prefer => {
                CertVerification::None
            }
            // libpq: "if a root CA file exists, the behavior of
            // sslmode=require will be the same as that of verify-ca".
            PostgresSslMode::Require if self.root_cert.is_some() => CertVerification::Ca,
            PostgresSslMode::Require => CertVerification::None,
            PostgresSslMode::VerifyCa => CertVerification::Ca,
            PostgresSslMode::VerifyFull => CertVerification::Full,
        }
    }

    /// Builds the connector, reading the certificate files. The error names
    /// what is wrong in words fit for a startup failure.
    pub fn connector(&self) -> Result<PostgresTlsConnector, String> {
        if self.root_cert.as_deref() == Some(SYSTEM_ROOT_CERT)
            && self.mode != PostgresSslMode::VerifyFull
        {
            // libpq refuses this too: trusting every public CA is only
            // meaningful when the host name is checked as well.
            return Err(format!(
                "sslrootcert=system needs sslmode=verify-full, not sslmode={}",
                self.mode.as_str()
            ));
        }
        if self.channel_binding == PostgresChannelBinding::Require
            && self.mode == PostgresSslMode::Disable
        {
            return Err(
                "channel_binding=require needs TLS, and sslmode=disable never encrypts".to_string(),
            );
        }
        if self.negotiation == PostgresSslNegotiation::Direct && !self.mode.wants_tls() {
            return Err(format!(
                "sslnegotiation=direct needs sslmode=require, verify-ca or verify-full, not \
                 sslmode={}",
                self.mode.as_str()
            ));
        }
        if self.crl.is_some() && self.verification() == CertVerification::None {
            return Err(format!(
                "sslcrl is set, but sslmode={} does not verify the server certificate; use \
                 verify-ca or verify-full, or require with sslrootcert",
                self.mode.as_str()
            ));
        }
        let protocol_versions = self.protocol_versions()?;
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = Arc::new(self.verifier(Arc::clone(&provider))?);
        let builder = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&protocol_versions)
            .map_err(|e| format!("TLS configuration: {e}"))?
            .dangerous()
            .with_custom_certificate_verifier(verifier);
        let mut config = match (&self.cert, &self.key) {
            (Some(cert), Some(key)) => {
                let chain = CertificateDer::pem_file_iter(cert)
                    .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
                    .map_err(|e| format!("sslcert {}: {e}", cert.display()))?;
                if chain.is_empty() {
                    return Err(format!(
                        "sslcert {}: no PEM certificate in the file",
                        cert.display()
                    ));
                }
                #[cfg(unix)]
                check_key_permissions(key)?;
                let key_der = PrivateKeyDer::from_pem_file(key).map_err(|e| match e {
                    PemError::NoItemsFound => format!(
                        "sslkey {}: no PEM private key in the file (an encrypted key is not \
                         supported)",
                        key.display()
                    ),
                    e => format!("sslkey {}: {e}", key.display()),
                })?;
                builder
                    .with_client_auth_cert(chain, key_der)
                    .map_err(|e| format!("sslcert/sslkey: {e}"))?
            }
            (None, None) => builder.with_no_client_auth(),
            (Some(_), None) => return Err("sslcert is set without sslkey".to_string()),
            (None, Some(_)) => return Err("sslkey is set without sslcert".to_string()),
        };
        if self.negotiation == PostgresSslNegotiation::Direct {
            // The server refuses a direct handshake that does not offer it.
            config.alpn_protocols = vec![b"postgresql".to_vec()];
        }
        Ok(MakeRustlsConnect::new(config))
    }

    /// The server certificate verifier these settings ask for.
    fn verifier(&self, provider: Arc<CryptoProvider>) -> Result<PostgresServerVerifier, String> {
        let verification = self.verification();
        let roots = match verification {
            CertVerification::None => None,
            CertVerification::Ca | CertVerification::Full => Some(Arc::new(self.load_roots()?)),
        };
        let revocation = match (&roots, &self.crl) {
            (Some(roots), Some(path)) => Some(
                WebPkiServerVerifier::builder_with_provider(
                    Arc::clone(roots),
                    Arc::clone(&provider),
                )
                .with_crls(load_crls(path)?)
                .enforce_revocation_expiration()
                .build()
                .map_err(|e| format!("sslcrl {}: {e}", path.display()))?,
            ),
            _ => None,
        };
        Ok(PostgresServerVerifier {
            roots,
            revocation,
            check_name: verification == CertVerification::Full,
            provider,
        })
    }

    /// The TLS versions between `ssl_min_protocol_version` and
    /// `ssl_max_protocol_version`; TLS 1.2 and 1.3 when neither is set.
    fn protocol_versions(&self) -> Result<Vec<&'static SupportedProtocolVersion>, String> {
        let supported: [(PostgresTlsVersion, &'static SupportedProtocolVersion); 2] = [
            (PostgresTlsVersion::Tls12, &rustls::version::TLS12),
            (PostgresTlsVersion::Tls13, &rustls::version::TLS13),
        ];
        let (min, max) = (self.min_protocol_version, self.max_protocol_version);
        if let (Some(min), Some(max)) = (min, max)
            && min > max
        {
            return Err(format!(
                "ssl_min_protocol_version={} is newer than ssl_max_protocol_version={}",
                min.as_str(),
                max.as_str()
            ));
        }
        if let Some(max) = max
            && max < PostgresTlsVersion::Tls12
        {
            return Err(format!(
                "ssl_max_protocol_version={}: the oldest supported version is TLSv1.2",
                max.as_str()
            ));
        }
        Ok(supported
            .into_iter()
            .filter(|(version, _)| {
                min.is_none_or(|min| *version >= min) && max.is_none_or(|max| *version <= max)
            })
            .map(|(_, version)| version)
            .collect())
    }

    fn load_roots(&self) -> Result<RootCertStore, String> {
        let mut roots = RootCertStore::empty();
        match self.root_cert.as_deref() {
            Some(path) if path != SYSTEM_ROOT_CERT => {
                let certs = CertificateDer::pem_file_iter(Path::new(path))
                    .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
                    .map_err(|e| format!("sslrootcert {path}: {e}"))?;
                let (added, _ignored) = roots.add_parsable_certificates(certs);
                if added == 0 {
                    return Err(format!(
                        "sslrootcert {path}: no usable PEM certificate in the file"
                    ));
                }
            }
            _ => {
                let native = rustls_native_certs::load_native_certs();
                roots.add_parsable_certificates(native.certs);
                if roots.is_empty() {
                    let errors: Vec<String> = native.errors.iter().map(|e| e.to_string()).collect();
                    return Err(format!(
                        "sslmode={} verifies the server certificate, but the platform trust store \
                         has no usable certificate{}; set sslrootcert to a PEM file of the \
                         database's CA",
                        self.mode.as_str(),
                        if errors.is_empty() {
                            String::new()
                        } else {
                            format!(" ({})", errors.join("; "))
                        }
                    ));
                }
            }
        }
        Ok(roots)
    }
}

/// Reads the revocation lists of a `sslcrl` file.
fn load_crls(path: &Path) -> Result<Vec<CertificateRevocationListDer<'static>>, String> {
    let crls = CertificateRevocationListDer::pem_file_iter(path)
        .and_then(|crls| crls.collect::<Result<Vec<_>, _>>())
        .map_err(|e| format!("sslcrl {}: {e}", path.display()))?;
    if crls.is_empty() {
        return Err(format!(
            "sslcrl {}: no PEM certificate revocation list in the file",
            path.display()
        ));
    }
    Ok(crls)
}

/// Whether a private key file with this owner and mode is open to others, by
/// libpq's rule: `0600` or less, or `0640` or less when root owns the file.
#[cfg(any(unix, test))]
fn key_file_is_exposed(owner: u32, mode: u32) -> bool {
    let forbidden = if owner == 0 { 0o037 } else { 0o077 };
    mode & forbidden != 0
}

/// Refuses a `sslkey` file that its group or others can use.
#[cfg(unix)]
fn check_key_permissions(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;

    let metadata =
        std::fs::metadata(path).map_err(|e| format!("sslkey {}: {e}", path.display()))?;
    if key_file_is_exposed(metadata.uid(), metadata.mode()) {
        return Err(format!(
            "sslkey {}: the file has group or world access ({:04o}); its permissions must be \
             u=rw (0600) or less, or u=rw,g=r (0640) or less if root owns it",
            path.display(),
            metadata.mode() & 0o7777
        ));
    }
    Ok(())
}

/// Checks the server certificate as far as the `sslmode` asks, and always
/// checks the handshake signatures, so the session (and the channel binding
/// SCRAM derives from it) belongs to the key in the presented certificate.
#[derive(Debug)]
struct PostgresServerVerifier {
    /// `None`: the chain is not checked (`prefer`, `require`).
    roots: Option<Arc<RootCertStore>>,
    /// Set with `sslcrl`: checks the chain against the roots, revocation, and
    /// then the host name.
    revocation: Option<Arc<WebPkiServerVerifier>>,
    check_name: bool,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PostgresServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if let Some(revocation) = &self.revocation {
            let verified = revocation.verify_server_cert(
                end_entity,
                intermediates,
                server_name,
                ocsp_response,
                now,
            );
            return match verified {
                // The name is checked last: the chain and its revocation
                // status have passed.
                Err(rustls::Error::InvalidCertificate(
                    CertificateError::NotValidForName
                    | CertificateError::NotValidForNameContext { .. },
                )) if !self.check_name => Ok(ServerCertVerified::assertion()),
                verified => verified,
            };
        }
        if let Some(roots) = &self.roots {
            let cert = ParsedCertificate::try_from(end_entity)?;
            rustls::client::verify_server_cert_signed_by_trust_anchor(
                &cert,
                roots,
                intermediates,
                now,
                self.provider.signature_verification_algorithms.all,
            )?;
            if self.check_name {
                rustls::client::verify_server_name(&cert, server_name)?;
            }
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// The TLS parameters found in a connection URL's query string. `None` where
/// the URL does not set one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UrlTlsParams {
    /// `sslmode`.
    pub mode: Option<PostgresSslMode>,
    /// `sslrootcert`.
    pub root_cert: Option<String>,
    /// `sslcert`.
    pub cert: Option<PathBuf>,
    /// `sslkey`.
    pub key: Option<PathBuf>,
    /// `channel_binding`.
    pub channel_binding: Option<PostgresChannelBinding>,
    /// `sslcrl`.
    pub crl: Option<PathBuf>,
    /// `sslnegotiation`.
    pub negotiation: Option<PostgresSslNegotiation>,
    /// `ssl_min_protocol_version`.
    pub min_protocol_version: Option<PostgresTlsVersion>,
    /// `ssl_max_protocol_version`.
    pub max_protocol_version: Option<PostgresTlsVersion>,
}

/// The query parameters [`take_tls_params`] reads.
const TLS_PARAMS: [&str; 9] = [
    "sslmode",
    "sslrootcert",
    "sslcert",
    "sslkey",
    "channel_binding",
    "sslcrl",
    "sslnegotiation",
    "ssl_min_protocol_version",
    "ssl_max_protocol_version",
];

/// Reads the TLS parameters (see the module documentation) from a URL query
/// string (without the `?`), percent-decoded. When a parameter repeats, the
/// last one wins, as in libpq. Returns the other `key=value` pairs verbatim.
///
/// An unknown value, and any other parameter whose name starts with `ssl` (in
/// any case), is an error. `source` names the setting the URL came from
/// (`HFS_DATABASE_URL`, ...) in it.
pub fn take_tls_params<'q>(
    query: &'q str,
    source: &str,
) -> Result<(UrlTlsParams, Vec<&'q str>), String> {
    let mut params = UrlTlsParams::default();
    let mut rest = Vec::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if !TLS_PARAMS.contains(&key) {
            if key
                .get(..3)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("ssl"))
            {
                return Err(unsupported_ssl_param_message(source, key));
            }
            rest.push(pair);
            continue;
        }
        let value = percent_decode(value);
        match key {
            "sslmode" => {
                params.mode = Some(
                    PostgresSslMode::parse(&value)
                        .ok_or_else(|| unknown_ssl_mode_message(source, &value))?,
                );
            }
            "sslrootcert" => params.root_cert = Some(value),
            "sslcert" => params.cert = Some(PathBuf::from(value)),
            "channel_binding" => {
                params.channel_binding = Some(
                    PostgresChannelBinding::parse(&value)
                        .ok_or_else(|| unknown_channel_binding_message(source, &value))?,
                );
            }
            "sslcrl" => params.crl = Some(PathBuf::from(value)),
            "sslnegotiation" => {
                params.negotiation =
                    Some(PostgresSslNegotiation::parse(&value).ok_or_else(|| {
                        format!(
                            "{source}: sslnegotiation {value:?} is not one of {}",
                            PostgresSslNegotiation::spellings()
                        )
                    })?);
            }
            "ssl_min_protocol_version" => {
                params.min_protocol_version = Some(parse_tls_version(source, key, &value)?);
            }
            "ssl_max_protocol_version" => {
                params.max_protocol_version = Some(parse_tls_version(source, key, &value)?);
            }
            _ => params.key = Some(PathBuf::from(value)),
        }
    }
    Ok((params, rest))
}

fn parse_tls_version(source: &str, key: &str, value: &str) -> Result<PostgresTlsVersion, String> {
    PostgresTlsVersion::parse(value).ok_or_else(|| {
        format!(
            "{source}: {key} {value:?} is not one of {}",
            PostgresTlsVersion::spellings()
        )
    })
}

/// `<source>: ...` for an `ssl*` parameter that is not one of [`TLS_PARAMS`].
/// Never carries the parameter's value, which can be a password.
fn unsupported_ssl_param_message(source: &str, key: &str) -> String {
    match key {
        "sslpassword" => format!(
            "{source}: sslpassword is not supported; use a client key without a password, in a \
             file only its owner can read"
        ),
        "sslcrldir" => format!(
            "{source}: sslcrldir is not supported; use sslcrl with one PEM file of revocation \
             lists"
        ),
        _ => format!(
            "{source}: TLS parameter {key:?} is not supported; the TLS parameters are {}",
            TLS_PARAMS.join(", ")
        ),
    }
}

/// `<source>: channel_binding "<value>" is not one of ...`.
pub fn unknown_channel_binding_message(source: &str, value: &str) -> String {
    format!(
        "{source}: channel_binding {value:?} is not one of {}",
        PostgresChannelBinding::spellings()
    )
}

/// `<source>: sslmode "<value>" is not one of ...`.
pub fn unknown_ssl_mode_message(source: &str, value: &str) -> String {
    format!(
        "{source}: sslmode {value:?} is not one of {}",
        PostgresSslMode::spellings()
    )
}

/// Splits the TLS parameters out of a `postgres://` / `postgresql://` URL and
/// returns the URL without them, for a driver that rejects the parameters it
/// does not know (`sslrootcert`, ...) or the modes it does not have
/// (`verify-ca`, ...). Any other string (a `key=value` connection string) is
/// returned unchanged with no parameters read.
pub fn split_tls_params(url: &str, source: &str) -> Result<(String, UrlTlsParams), String> {
    let is_url = url.starts_with("postgres://") || url.starts_with("postgresql://");
    let Some((base, query)) = url.split_once('?').filter(|_| is_url) else {
        return Ok((url.to_string(), UrlTlsParams::default()));
    };
    let (params, rest) = take_tls_params(query, source)?;
    let stripped = if rest.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", rest.join("&"))
    };
    Ok((stripped, params))
}

/// Decodes `%XX` escapes (and nothing else: a `+` stays a `+`, as libpq reads
/// a URI). An invalid escape is kept as written.
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(byte) = bytes
                .get(i + 1..i + 3)
                .and_then(|hex| std::str::from_utf8(hex).ok())
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Logs, once per process for each `target` and mode, whether the connection
/// `client` holds is encrypted, read from `pg_stat_ssl` on the server.
///
/// `disable` is logged at INFO: cleartext was asked for. `allow` / `prefer`
/// falling back to cleartext is a WARN, since the operator may not know the
/// server refused TLS. A failed probe is logged at DEBUG only.
pub async fn log_connection_security(
    client: &tokio_postgres::Client,
    service: &str,
    target: &str,
    settings: &PostgresTlsSettings,
) {
    static LOGGED: OnceLock<Mutex<HashSet<(String, String, PostgresSslMode)>>> = OnceLock::new();
    let key = (service.to_string(), target.to_string(), settings.mode);
    {
        let mut logged = LOGGED
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !logged.insert(key) {
            return;
        }
    }
    let sslmode = settings.mode.as_str();
    let channel_binding = settings.channel_binding.as_str();
    let probe = client
        .query_opt(
            "SELECT ssl, version FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
            &[],
        )
        .await;
    let row = match probe {
        Ok(Some(row)) => row,
        Ok(None) => {
            tracing::debug!(
                service,
                target,
                sslmode,
                "pg_stat_ssl has no row for this session"
            );
            return;
        }
        Err(e) => {
            tracing::debug!(service, target, sslmode, error = %e, "could not read pg_stat_ssl");
            return;
        }
    };
    let encrypted: bool = row.try_get(0).unwrap_or(false);
    if encrypted {
        let tls_version: Option<String> = row.try_get(1).ok().flatten();
        tracing::info!(
            service,
            target,
            sslmode,
            channel_binding,
            tls_version = tls_version.as_deref().unwrap_or("unknown"),
            certificate_verification = settings.verification().as_str(),
            "PostgreSQL connection is encrypted"
        );
    } else if settings.mode == PostgresSslMode::Disable {
        tracing::info!(
            service,
            target,
            sslmode,
            channel_binding,
            "PostgreSQL connection is not encrypted (sslmode=disable)"
        );
    } else {
        tracing::warn!(
            service,
            target,
            sslmode,
            channel_binding,
            "PostgreSQL connection is not encrypted: the server did not accept TLS; set \
             sslmode=require (or verify-full) to refuse a cleartext connection"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/pg_tls")
            .join(name)
    }

    fn server_chain() -> Vec<CertificateDer<'static>> {
        CertificateDer::pem_file_iter(fixture("server.pem"))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    fn verifier(root: &str, check_name: bool) -> PostgresServerVerifier {
        let settings = PostgresTlsSettings {
            mode: PostgresSslMode::VerifyCa,
            root_cert: Some(fixture(root).display().to_string()),
            ..Default::default()
        };
        PostgresServerVerifier {
            roots: Some(Arc::new(settings.load_roots().unwrap())),
            revocation: None,
            check_name,
            provider: Arc::new(rustls::crypto::ring::default_provider()),
        }
    }

    fn check(verifier: &PostgresServerVerifier, host: &str) -> Result<(), rustls::Error> {
        let chain = server_chain();
        verifier
            .verify_server_cert(
                &chain[0],
                &chain[1..],
                &ServerName::try_from(host.to_string()).unwrap(),
                &[],
                UnixTime::now(),
            )
            .map(|_| ())
    }

    #[test]
    fn modes_parse_in_any_case_and_rank_weakest_first() {
        for mode in PostgresSslMode::ALL {
            assert_eq!(PostgresSslMode::parse(mode.as_str()), Some(mode));
            assert_eq!(
                PostgresSslMode::parse(&mode.as_str().to_ascii_uppercase()),
                Some(mode)
            );
        }
        assert_eq!(PostgresSslMode::parse("requier"), None);
        assert_eq!(PostgresSslMode::parse(""), None);
        assert!(PostgresSslMode::Disable < PostgresSslMode::Allow);
        assert!(PostgresSslMode::Allow < PostgresSslMode::Prefer);
        assert!(PostgresSslMode::Prefer < PostgresSslMode::Require);
        assert!(PostgresSslMode::Require < PostgresSslMode::VerifyCa);
        assert!(PostgresSslMode::VerifyCa < PostgresSslMode::VerifyFull);
        assert!(!PostgresSslMode::Prefer.wants_tls());
        assert!(PostgresSslMode::Require.wants_tls());
    }

    #[test]
    fn verification_follows_libpq() {
        let with = |mode, root: Option<&str>| PostgresTlsSettings {
            mode,
            root_cert: root.map(str::to_string),
            ..Default::default()
        };
        assert_eq!(
            with(PostgresSslMode::Prefer, Some("/ca.pem")).verification(),
            CertVerification::None
        );
        assert_eq!(
            with(PostgresSslMode::Require, None).verification(),
            CertVerification::None
        );
        assert_eq!(
            with(PostgresSslMode::Require, Some("/ca.pem")).verification(),
            CertVerification::Ca
        );
        assert_eq!(
            with(PostgresSslMode::VerifyCa, None).verification(),
            CertVerification::Ca
        );
        assert_eq!(
            with(PostgresSslMode::VerifyFull, None).verification(),
            CertVerification::Full
        );
    }

    #[test]
    fn verify_ca_accepts_the_right_ca_whatever_the_host_name() {
        let ca = verifier("ca.pem", false);
        check(&ca, "localhost").unwrap();
        check(&ca, "db.example.internal").unwrap();
    }

    #[test]
    fn a_certificate_from_another_ca_is_refused() {
        for check_name in [false, true] {
            let err = check(&verifier("other-ca.pem", check_name), "localhost").unwrap_err();
            assert!(
                matches!(err, rustls::Error::InvalidCertificate(_)),
                "{err:?}"
            );
        }
    }

    #[test]
    fn verify_full_checks_the_host_name_and_ip() {
        let full = verifier("ca.pem", true);
        check(&full, "localhost").unwrap();
        check(&full, "127.0.0.1").unwrap();
        let err = check(&full, "db.example.internal").unwrap_err();
        assert!(
            matches!(err, rustls::Error::InvalidCertificate(_)),
            "{err:?}"
        );
        assert!(check(&full, "127.0.0.2").is_err());
    }

    #[test]
    fn no_verification_accepts_any_chain() {
        let none = PostgresServerVerifier {
            roots: None,
            revocation: None,
            check_name: false,
            provider: Arc::new(rustls::crypto::ring::default_provider()),
        };
        check(&none, "db.example.internal").unwrap();
    }

    /// The client key fixture in a file only its owner can read: a checkout
    /// leaves the fixture itself open to group and others.
    fn private_key() -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), std::fs::read(fixture("client.key")).unwrap()).unwrap();
        file
    }

    #[test]
    fn connector_builds_for_every_mode_and_reads_the_files() {
        let key = private_key();
        for mode in PostgresSslMode::ALL {
            let settings = PostgresTlsSettings {
                mode,
                root_cert: Some(fixture("ca.pem").display().to_string()),
                cert: Some(fixture("client.pem")),
                key: Some(key.path().to_path_buf()),
                ..Default::default()
            };
            settings.connector().unwrap();
        }
    }

    #[test]
    fn connector_refuses_bad_file_settings() {
        let err = |settings: PostgresTlsSettings| settings.connector().err().unwrap();
        let missing = err(PostgresTlsSettings {
            mode: PostgresSslMode::VerifyCa,
            root_cert: Some("/nonexistent/root.crt".to_string()),
            ..Default::default()
        });
        assert!(
            missing.contains("sslrootcert /nonexistent/root.crt"),
            "{missing}"
        );
        let not_pem = err(PostgresTlsSettings {
            mode: PostgresSslMode::VerifyFull,
            root_cert: Some(fixture("client.key").display().to_string()),
            ..Default::default()
        });
        assert!(not_pem.contains("no usable PEM certificate"), "{not_pem}");
        let half = err(PostgresTlsSettings {
            mode: PostgresSslMode::Require,
            cert: Some(fixture("client.pem")),
            ..Default::default()
        });
        assert!(half.contains("sslcert is set without sslkey"), "{half}");
        let system = err(PostgresTlsSettings {
            mode: PostgresSslMode::Require,
            root_cert: Some(SYSTEM_ROOT_CERT.to_string()),
            ..Default::default()
        });
        assert!(system.contains("needs sslmode=verify-full"), "{system}");
    }

    #[test]
    fn tls_params_last_wins_and_are_percent_decoded() {
        let (params, rest) = take_tls_params(
            "sslmode=disable&application_name=x&sslmode=verify%2Dfull&sslrootcert=%2Fetc%2Fca.pem&sslcert=/c.pem&sslkey=/k.pem",
            "HFS_DATABASE_URL",
        )
        .unwrap();
        assert_eq!(params.mode, Some(PostgresSslMode::VerifyFull));
        assert_eq!(params.root_cert.as_deref(), Some("/etc/ca.pem"));
        assert_eq!(params.cert, Some(PathBuf::from("/c.pem")));
        assert_eq!(params.key, Some(PathBuf::from("/k.pem")));
        assert_eq!(rest, vec!["application_name=x"]);

        let err = take_tls_params("sslmode=requier", "HFS_AUDIT_DATABASE_URL").unwrap_err();
        assert!(
            err.starts_with("HFS_AUDIT_DATABASE_URL: sslmode \"requier\""),
            "{err}"
        );
        assert!(err.contains("allow"), "{err}");
    }

    #[test]
    fn split_tls_params_strips_only_the_tls_parameters() {
        let (url, params) = split_tls_params(
            "postgres://u:p@db:5432/hts?application_name=hts&sslmode=verify-ca&sslrootcert=/ca.pem",
            "HTS_DATABASE_URL",
        )
        .unwrap();
        assert_eq!(url, "postgres://u:p@db:5432/hts?application_name=hts");
        assert_eq!(params.mode, Some(PostgresSslMode::VerifyCa));

        let (url, params) =
            split_tls_params("postgresql://u@db/hts?sslmode=require", "HTS_DATABASE_URL").unwrap();
        assert_eq!(url, "postgresql://u@db/hts");
        assert_eq!(params.mode, Some(PostgresSslMode::Require));

        let dsn = "host=db user=u sslmode=require";
        let (url, params) = split_tls_params(dsn, "HTS_DATABASE_URL").unwrap();
        assert_eq!(url, dsn);
        assert_eq!(params, UrlTlsParams::default());
    }

    #[test]
    fn channel_binding_parses_in_any_case_and_ranks_weakest_first() {
        for mode in PostgresChannelBinding::ALL {
            assert_eq!(PostgresChannelBinding::parse(mode.as_str()), Some(mode));
            assert_eq!(
                PostgresChannelBinding::parse(&mode.as_str().to_ascii_uppercase()),
                Some(mode)
            );
        }
        assert_eq!(PostgresChannelBinding::parse("required"), None);
        assert_eq!(PostgresChannelBinding::parse(""), None);
        assert!(PostgresChannelBinding::Disable < PostgresChannelBinding::Prefer);
        assert!(PostgresChannelBinding::Prefer < PostgresChannelBinding::Require);
        assert_eq!(
            PostgresChannelBinding::default(),
            PostgresChannelBinding::Prefer
        );
        assert_eq!(
            PostgresChannelBinding::Require.driver_mode(),
            tokio_postgres::config::ChannelBinding::Require
        );
        assert_eq!(
            PostgresChannelBinding::Disable.driver_mode(),
            tokio_postgres::config::ChannelBinding::Disable
        );
    }

    #[test]
    fn channel_binding_is_read_from_the_query_string() {
        let (params, rest) = take_tls_params(
            "channel_binding=disable&sslmode=require&application_name=x&channel_binding=Require",
            "HFS_DATABASE_URL",
        )
        .unwrap();
        assert_eq!(
            params.channel_binding,
            Some(PostgresChannelBinding::Require)
        );
        assert_eq!(params.mode, Some(PostgresSslMode::Require));
        assert_eq!(rest, vec!["application_name=x"]);

        let (params, _) = take_tls_params("sslmode=require", "HFS_DATABASE_URL").unwrap();
        assert_eq!(params.channel_binding, None);

        let err = take_tls_params("channel_binding=required", "HTS_DATABASE_URL").unwrap_err();
        assert!(
            err.starts_with("HTS_DATABASE_URL: channel_binding \"required\""),
            "{err}"
        );
        assert!(err.contains("disable, prefer, require"), "{err}");

        let (url, params) = split_tls_params(
            "postgres://u:p@db/hts?sslmode=require&channel_binding=require",
            "HTS_DATABASE_URL",
        )
        .unwrap();
        assert_eq!(url, "postgres://u:p@db/hts");
        assert_eq!(
            params.channel_binding,
            Some(PostgresChannelBinding::Require)
        );
    }

    #[test]
    fn channel_binding_require_is_refused_without_tls() {
        let with = |mode, channel_binding| PostgresTlsSettings {
            mode,
            channel_binding,
            ..Default::default()
        };
        let err = with(PostgresSslMode::Disable, PostgresChannelBinding::Require)
            .connector()
            .err()
            .unwrap();
        assert!(err.contains("channel_binding=require needs TLS"), "{err}");
        assert!(err.contains("sslmode=disable"), "{err}");
        for channel_binding in [
            PostgresChannelBinding::Disable,
            PostgresChannelBinding::Prefer,
        ] {
            with(PostgresSslMode::Disable, channel_binding)
                .connector()
                .unwrap();
        }
        for mode in [
            PostgresSslMode::Allow,
            PostgresSslMode::Prefer,
            PostgresSslMode::Require,
        ] {
            for channel_binding in PostgresChannelBinding::ALL {
                with(mode, channel_binding).connector().unwrap();
            }
        }
    }

    #[test]
    fn a_refused_channel_binding_is_explained() {
        let driver = "authentication error: server did not use channel binding".to_string();
        let require = PostgresTlsSettings {
            mode: PostgresSslMode::Require,
            channel_binding: PostgresChannelBinding::Require,
            ..Default::default()
        };
        let text = require.explain_connection_error(driver.clone());
        assert!(text.starts_with(&driver), "{text}");
        assert!(text.contains("channel_binding=require needs"), "{text}");
        assert!(text.contains("SCRAM-SHA-256-PLUS"), "{text}");
        assert!(text.contains("sslmode=require"), "{text}");

        let other = "db error: FATAL: password authentication failed".to_string();
        assert_eq!(require.explain_connection_error(other.clone()), other);
        assert_eq!(
            PostgresTlsSettings::default().explain_connection_error(driver.clone()),
            driver
        );
    }

    #[test]
    fn the_pool_builder_accepts_every_channel_binding_mode() {
        for channel_binding in PostgresChannelBinding::ALL {
            let settings = PostgresTlsSettings {
                mode: PostgresSslMode::Require,
                channel_binding,
                ..Default::default()
            };
            let mut config = deadpool_postgres::Config::new();
            config.host = Some("localhost".to_string());
            config.dbname = Some("postgres".to_string());
            config.user = Some("postgres".to_string());
            let pool = settings
                .pool_builder(&config, settings.connector().unwrap())
                .unwrap()
                .runtime(deadpool_postgres::Runtime::Tokio1)
                .build();
            assert!(pool.is_ok(), "{}", channel_binding.as_str());
        }
    }

    /// A moment inside the validity of the `crl-*` fixtures and `crl.pem`.
    const CRL_CURRENT: u64 = 1_800_000_000;
    /// A moment after `crl.pem`'s next update, inside the certificates' validity.
    const CRL_EXPIRED: u64 = 4_950_000_000;

    fn check_revocation(
        mode: PostgresSslMode,
        root: &str,
        server: &str,
        host: &str,
        now: u64,
    ) -> Result<(), rustls::Error> {
        let verifier = PostgresTlsSettings {
            mode,
            root_cert: Some(fixture(root).display().to_string()),
            crl: Some(fixture("crl.pem")),
            ..Default::default()
        }
        .verifier(Arc::new(rustls::crypto::ring::default_provider()))
        .unwrap();
        let cert = CertificateDer::from_pem_file(fixture(server)).unwrap();
        verifier
            .verify_server_cert(
                &cert,
                &[],
                &ServerName::try_from(host.to_string()).unwrap(),
                &[],
                UnixTime::since_unix_epoch(std::time::Duration::from_secs(now)),
            )
            .map(|_| ())
    }

    #[test]
    fn a_revoked_certificate_is_refused_in_every_verifying_mode() {
        for mode in [
            PostgresSslMode::Require,
            PostgresSslMode::VerifyCa,
            PostgresSslMode::VerifyFull,
        ] {
            check_revocation(
                mode,
                "crl-ca.pem",
                "crl-server.pem",
                "localhost",
                CRL_CURRENT,
            )
            .unwrap();
            for host in ["localhost", "db.example.internal"] {
                let err =
                    check_revocation(mode, "crl-ca.pem", "crl-revoked.pem", host, CRL_CURRENT)
                        .unwrap_err();
                assert_eq!(
                    err,
                    rustls::Error::InvalidCertificate(CertificateError::Revoked),
                    "sslmode={} host={host}",
                    mode.as_str()
                );
            }
        }
    }

    #[test]
    fn with_a_crl_only_verify_full_checks_the_host_name() {
        let other_host = |mode| {
            check_revocation(
                mode,
                "crl-ca.pem",
                "crl-server.pem",
                "db.example.internal",
                CRL_CURRENT,
            )
        };
        other_host(PostgresSslMode::Require).unwrap();
        other_host(PostgresSslMode::VerifyCa).unwrap();
        let err = other_host(PostgresSslMode::VerifyFull).unwrap_err();
        assert!(
            matches!(
                err,
                rustls::Error::InvalidCertificate(
                    CertificateError::NotValidForName
                        | CertificateError::NotValidForNameContext { .. }
                )
            ),
            "{err:?}"
        );
    }

    #[test]
    fn a_crl_that_is_expired_or_from_another_ca_is_refused() {
        let expired = check_revocation(
            PostgresSslMode::VerifyCa,
            "crl-ca.pem",
            "crl-server.pem",
            "localhost",
            CRL_EXPIRED,
        )
        .unwrap_err();
        assert!(
            matches!(
                expired,
                rustls::Error::InvalidCertificate(
                    CertificateError::ExpiredRevocationList
                        | CertificateError::ExpiredRevocationListContext { .. }
                )
            ),
            "{expired:?}"
        );
        let unknown = check_revocation(
            PostgresSslMode::VerifyCa,
            "ca.pem",
            "server.pem",
            "localhost",
            CRL_CURRENT,
        )
        .unwrap_err();
        assert_eq!(
            unknown,
            rustls::Error::InvalidCertificate(CertificateError::UnknownRevocationStatus)
        );
        let untrusted = check_revocation(
            PostgresSslMode::VerifyCa,
            "other-ca.pem",
            "crl-server.pem",
            "localhost",
            CRL_CURRENT,
        )
        .unwrap_err();
        assert!(
            matches!(untrusted, rustls::Error::InvalidCertificate(_)),
            "{untrusted:?}"
        );
    }

    #[test]
    fn connector_reads_the_crl_and_refuses_one_it_cannot_use() {
        let connector = |mode, root: Option<&str>, crl: &str| {
            PostgresTlsSettings {
                mode,
                root_cert: root.map(|root| fixture(root).display().to_string()),
                crl: Some(fixture(crl)),
                ..Default::default()
            }
            .connector()
        };
        for mode in [
            PostgresSslMode::Require,
            PostgresSslMode::VerifyCa,
            PostgresSslMode::VerifyFull,
        ] {
            connector(mode, Some("crl-ca.pem"), "crl.pem").unwrap();
        }
        for (mode, root) in [
            (PostgresSslMode::Disable, None),
            (PostgresSslMode::Prefer, Some("crl-ca.pem")),
            (PostgresSslMode::Require, None),
        ] {
            let err = connector(mode, root, "crl.pem").err().unwrap();
            assert!(
                err.contains(&format!(
                    "sslcrl is set, but sslmode={} does not verify",
                    mode.as_str()
                )),
                "{err}"
            );
        }
        let refused = |crl| {
            connector(PostgresSslMode::VerifyCa, Some("crl-ca.pem"), crl)
                .err()
                .unwrap()
        };
        let missing = refused("missing-crl.pem");
        assert!(
            missing.starts_with("sslcrl ") && missing.contains("missing-crl.pem"),
            "{missing}"
        );
        let not_a_crl = refused("crl-server.pem");
        assert!(
            not_a_crl.contains("no PEM certificate revocation list"),
            "{not_a_crl}"
        );
    }

    #[test]
    fn a_key_open_to_group_or_others_is_exposed() {
        let root = 0;
        let user = 1000;
        for mode in [0o100400, 0o100600, 0o100700] {
            assert!(!key_file_is_exposed(user, mode), "{mode:o}");
            assert!(!key_file_is_exposed(root, mode), "{mode:o}");
        }
        assert!(!key_file_is_exposed(root, 0o100640));
        assert!(key_file_is_exposed(user, 0o100640));
        for mode in [0o100660, 0o100650, 0o100604, 0o100644, 0o100666] {
            assert!(key_file_is_exposed(user, mode), "{mode:o}");
            assert!(key_file_is_exposed(root, mode), "{mode:o}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn connector_refuses_a_key_file_others_can_read() {
        use std::os::unix::fs::PermissionsExt;

        let key = private_key();
        let settings = PostgresTlsSettings {
            mode: PostgresSslMode::Require,
            cert: Some(fixture("client.pem")),
            key: Some(key.path().to_path_buf()),
            ..Default::default()
        };
        settings.connector().unwrap();
        std::fs::set_permissions(key.path(), std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = settings.connector().err().unwrap();
        assert!(
            err.starts_with("sslkey ") && err.contains("has group or world access (0644)"),
            "{err}"
        );
    }

    #[test]
    fn an_encrypted_client_key_is_refused_with_the_reason() {
        let key = private_key();
        std::fs::write(
            key.path(),
            "-----BEGIN ENCRYPTED PRIVATE KEY-----\nMAA=\n-----END ENCRYPTED PRIVATE KEY-----\n",
        )
        .unwrap();
        let err = PostgresTlsSettings {
            mode: PostgresSslMode::Require,
            cert: Some(fixture("client.pem")),
            key: Some(key.path().to_path_buf()),
            ..Default::default()
        }
        .connector()
        .err()
        .unwrap();
        assert!(err.contains("an encrypted key is not supported"), "{err}");
    }

    #[test]
    fn protocol_versions_bound_what_the_connector_offers() {
        use PostgresTlsVersion::*;
        let versions = |min_protocol_version, max_protocol_version| {
            PostgresTlsSettings {
                min_protocol_version,
                max_protocol_version,
                ..Default::default()
            }
            .protocol_versions()
            .map(|versions| versions.iter().map(|v| v.version).collect::<Vec<_>>())
        };
        let tls12 = rustls::ProtocolVersion::TLSv1_2;
        let tls13 = rustls::ProtocolVersion::TLSv1_3;
        for min in [None, Some(Tls10), Some(Tls11), Some(Tls12)] {
            assert_eq!(versions(min, None).unwrap(), [tls12, tls13]);
        }
        assert_eq!(versions(Some(Tls13), None).unwrap(), [tls13]);
        assert_eq!(versions(None, Some(Tls12)).unwrap(), [tls12]);
        assert_eq!(versions(Some(Tls13), Some(Tls13)).unwrap(), [tls13]);

        let err = versions(Some(Tls13), Some(Tls12)).unwrap_err();
        assert!(
            err.contains("ssl_min_protocol_version=TLSv1.3 is newer than"),
            "{err}"
        );
        let err = versions(None, Some(Tls11)).unwrap_err();
        assert!(
            err.contains("ssl_max_protocol_version=TLSv1.1: the oldest supported"),
            "{err}"
        );
    }

    #[test]
    fn direct_negotiation_needs_a_mode_that_always_encrypts() {
        for mode in PostgresSslMode::ALL {
            let built = PostgresTlsSettings {
                mode,
                root_cert: Some(fixture("ca.pem").display().to_string()),
                negotiation: PostgresSslNegotiation::Direct,
                ..Default::default()
            }
            .connector();
            assert_eq!(built.is_ok(), mode.wants_tls(), "{}", mode.as_str());
            if let Err(err) = built {
                assert!(err.contains("sslnegotiation=direct needs"), "{err}");
            }
        }
    }

    #[test]
    fn the_other_tls_parameters_are_read_from_the_query_string() {
        let (params, rest) = take_tls_params(
            "sslcrl=%2Fetc%2Fcrl.pem&sslnegotiation=Direct&application_name=x\
             &ssl_min_protocol_version=TLSv1.2&ssl_max_protocol_version=tlsv1.3",
            "HFS_DATABASE_URL",
        )
        .unwrap();
        assert_eq!(params.crl, Some(PathBuf::from("/etc/crl.pem")));
        assert_eq!(params.negotiation, Some(PostgresSslNegotiation::Direct));
        assert_eq!(params.min_protocol_version, Some(PostgresTlsVersion::Tls12));
        assert_eq!(params.max_protocol_version, Some(PostgresTlsVersion::Tls13));
        assert_eq!(rest, vec!["application_name=x"]);

        for (query, message) in [
            (
                "sslnegotiation=later",
                "HTS_DATABASE_URL: sslnegotiation \"later\" is not one of postgres, direct",
            ),
            (
                "ssl_min_protocol_version=SSLv3",
                "HTS_DATABASE_URL: ssl_min_protocol_version \"SSLv3\" is not one of TLSv1, ",
            ),
            (
                "ssl_max_protocol_version=1.3",
                "HTS_DATABASE_URL: ssl_max_protocol_version \"1.3\" is not one of TLSv1, ",
            ),
        ] {
            let err = take_tls_params(query, "HTS_DATABASE_URL").unwrap_err();
            assert!(err.starts_with(message), "{err}");
        }
    }

    #[test]
    fn an_unsupported_ssl_parameter_is_refused_without_its_value() {
        for (key, reason) in [
            ("sslpassword", "sslpassword is not supported"),
            ("sslcrldir", "use sslcrl"),
            ("sslcompression", "\"sslcompression\" is not supported"),
            ("ssl", "\"ssl\" is not supported"),
            ("SSLMODE", "\"SSLMODE\" is not supported"),
        ] {
            let err = take_tls_params(
                &format!("application_name=x&{key}=s3cret"),
                "HFS_DATABASE_URL",
            )
            .unwrap_err();
            assert!(err.starts_with("HFS_DATABASE_URL: "), "{err}");
            assert!(err.contains(reason), "{err}");
            assert!(!err.contains("s3cret"), "{err}");
        }
        let (params, rest) =
            take_tls_params("options=ssl&connect_timeout=3", "HFS_DATABASE_URL").unwrap();
        assert_eq!(params, UrlTlsParams::default());
        assert_eq!(rest, vec!["options=ssl", "connect_timeout=3"]);
    }

    #[test]
    fn the_driver_config_carries_the_negotiation() {
        let mut config = deadpool_postgres::Config::new();
        config.host = Some("localhost".to_string());
        config.dbname = Some("postgres".to_string());
        config.user = Some("postgres".to_string());
        for negotiation in PostgresSslNegotiation::ALL {
            let settings = PostgresTlsSettings {
                mode: PostgresSslMode::Require,
                negotiation,
                ..Default::default()
            };
            assert_eq!(
                settings
                    .driver_config(&config)
                    .unwrap()
                    .get_ssl_negotiation(),
                negotiation.driver_negotiation()
            );
        }
    }

    #[test]
    fn the_driver_config_carries_the_channel_binding() {
        let mut config = deadpool_postgres::Config::new();
        config.host = Some("localhost".to_string());
        config.dbname = Some("postgres".to_string());
        config.user = Some("postgres".to_string());
        for channel_binding in PostgresChannelBinding::ALL {
            let settings = PostgresTlsSettings {
                mode: PostgresSslMode::Require,
                channel_binding,
                ..Default::default()
            };
            assert_eq!(
                settings
                    .driver_config(&config)
                    .unwrap()
                    .get_channel_binding(),
                channel_binding.driver_mode()
            );
        }
    }
}

//! Remote input fetching for Bulk Data **Submit**.
//!
//! As the Data Consumer, HFS fetches the Bulk Export Manifest referenced by the
//! `manifestUrl` kickoff parameter and then streams each NDJSON file it lists.
//! This module defines the [`SubmitInputFetcher`] abstraction the worker uses; the
//! concrete HTTP implementation (built on `reqwest`) lives in the `helios-rest`
//! crate to keep `helios-persistence` free of an HTTP-client dependency.

use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
use tokio::io::AsyncBufRead;

use crate::core::bulk_export::ExportJobId;
use crate::core::bulk_submit::SubmissionId;
use crate::error::StorageResult;
use crate::tenant::TenantId;

/// A single file entry in a fetched Bulk Export Manifest (`output` / `deleted`).
#[derive(Debug, Clone, Deserialize)]
pub struct RemoteFile {
    /// FHIR resource type contained in the file (absent for `deleted` bundles).
    #[serde(rename = "type", default)]
    pub resource_type: Option<String>,
    /// URL to download the file from.
    pub url: String,
    /// Declared resource count, if provided.
    #[serde(default)]
    pub count: Option<u64>,
}

/// A Bulk Export Manifest fetched from a Data Provider's `manifestUrl`.
///
/// Parsed leniently, so that provider-specific extensions or omitted optional
/// fields do not fail the fetch, except for `output`: the manifest requires
/// it, and without it any JSON object a URL answered would pass as a manifest
/// with no files and complete the submission empty. Only a JSON object is a
/// manifest: the derived deserializer would also take an array as the fields
/// in declaration order, so `[false,[]]` would pass as one.
#[derive(Debug, Clone, Default)]
pub struct RemoteManifest {
    /// Whether the referenced files require an OAuth bearer token to download.
    pub requires_access_token: bool,
    /// Files containing resources to ingest (create/update).
    pub output: Vec<RemoteFile>,
    /// Files containing transaction Bundles describing resources to delete.
    pub deleted: Vec<RemoteFile>,
}

impl<'de> Deserialize<'de> for RemoteManifest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Fields {
            #[serde(rename = "requiresAccessToken", default)]
            requires_access_token: bool,
            output: Vec<RemoteFile>,
            #[serde(default)]
            deleted: Vec<RemoteFile>,
        }

        struct ObjectOnly;

        impl<'de> serde::de::Visitor<'de> for ObjectOnly {
            type Value = Fields;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a Bulk Export manifest object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Fields, A::Error> {
                Fields::deserialize(serde::de::value::MapAccessDeserializer::new(map))
            }
        }

        let fields = deserializer.deserialize_map(ObjectOnly)?;
        Ok(Self {
            requires_access_token: fields.requires_access_token,
            output: fields.output,
            deleted: fields.deleted,
        })
    }
}

/// Why a [`FileTokenProvider`] attached no bearer token to a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileTokenError {
    /// The OAuth metadata URL, or the token endpoint it names, is outside the
    /// providers the operator trusts; no client assertion was presented.
    UntrustedProvider {
        /// The metadata URL or token endpoint, reduced to its origin.
        origin: String,
    },
    /// The request's destination is neither the token endpoint's origin nor a
    /// destination the operator named for that token endpoint, so the token
    /// obtained there was withheld.
    UntrustedDestination {
        /// Origin of the URL the request was for.
        destination: String,
        /// Origin of the token endpoint that issued the token.
        token_origin: String,
    },
    /// A URL at `origin` is not at a location mapped to the submission's
    /// tenant (`HFS_BULK_SUBMIT_PROVIDER_TENANTS`), so HFS does not spend its
    /// outbound client identity, or a token obtained with it, there on that
    /// tenant's behalf.
    UnboundProvider {
        /// The metadata URL, the token endpoint or the request's
        /// destination, reduced to its origin.
        origin: String,
        /// The tenant the submission belongs to.
        tenant: String,
    },
    /// A URL is at a Data Provider location the operator restricted to
    /// listed clients (`HFS_BULK_SUBMIT_PROVIDER_CLIENTS`, #3249), and the
    /// client that owns the submission is not one of them, so HFS does not
    /// spend its outbound client identity there on that client's behalf.
    UnboundClient {
        /// The restricted location: an origin, or an origin and a path
        /// prefix.
        location: String,
        /// The submission's recorded owner (the token `sub` of the client
        /// that kicked it off); `None` when no owner is recorded.
        client: Option<String>,
    },
    /// Discovery or the token request did not yield a token.
    Unavailable(String),
}

impl std::fmt::Display for FileTokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UntrustedProvider { origin } => write!(
                f,
                "{origin} is not a trusted bulk-submit provider (HFS_BULK_SUBMIT_TRUSTED_PROVIDERS)"
            ),
            Self::UntrustedDestination {
                destination,
                token_origin,
            } => write!(
                f,
                "the token is withheld from {destination}: it is not the token endpoint's origin \
                 ({token_origin}) and HFS_BULK_SUBMIT_TRUSTED_PROVIDERS does not name it as a \
                 destination of that provider ({token_origin}=>{destination})"
            ),
            Self::UnboundProvider { origin, tenant } => write!(
                f,
                "{origin} is not a Data Provider of tenant '{tenant}': map it in \
                 HFS_BULK_SUBMIT_PROVIDER_TENANTS ({origin}={tenant})"
            ),
            Self::UnboundClient {
                location,
                client: Some(client),
            } => write!(
                f,
                "{location} admits only the clients listed for it in \
                 HFS_BULK_SUBMIT_PROVIDER_CLIENTS, and client '{client}', which owns the \
                 submission, is not one of them ({location}={client})"
            ),
            Self::UnboundClient {
                location,
                client: None,
            } => write!(
                f,
                "{location} admits only the clients listed for it in \
                 HFS_BULK_SUBMIT_PROVIDER_CLIENTS, and the submission has no recorded owner"
            ),
            Self::Unavailable(reason) => write!(f, "no token could be obtained: {reason}"),
        }
    }
}

impl std::error::Error for FileTokenError {}

/// Optional hook for acquiring an OAuth bearer token to fetch protected files.
///
/// Wired by the HFS binary in Phase 5 to a SMART Backend Services client
/// (`client_credentials` + `private_key_jwt`). The token is requested with **read
/// scopes** for the manifest's resource types — never the `system/bulk-submit`
/// operation scope (see the spec's file-retrieval authorization rule).
#[async_trait]
pub trait FileTokenProvider: Send + Sync {
    /// Returns a bearer token (without the `Bearer ` prefix) for a request to
    /// `destination`, obtained through the given OAuth metadata endpoints with
    /// `scope`.
    ///
    /// The metadata URLs and the destination both come from the submitter, so
    /// the implementation decides whether the token may be presented to that
    /// destination at all: a token minted at one provider's endpoint must not
    /// travel to a host the submitter chose. `tenant` is the tenant the
    /// submission belongs to: HFS uses its outbound identity only at a
    /// provider the operator mapped to that tenant, and a token obtained for
    /// one tenant is never served to another. `owner` is the submission's
    /// recorded owner, the token `sub` of the client that kicked it off
    /// (`None` when none is recorded): at a provider location the operator
    /// restricted to listed clients, HFS uses its identity only for a listed
    /// owner (#3249).
    async fn token(
        &self,
        tenant: &TenantId,
        owner: Option<&str>,
        oauth_metadata_urls: &[String],
        scope: &str,
        destination: &str,
    ) -> Result<String, FileTokenError>;
}

/// What [`SubmitInputFetcher::open_file_stream`] yields: the reader over the
/// file and its total size in bytes when the source advertises one.
pub type OpenedFile = (Box<dyn AsyncBufRead + Send + Unpin>, Option<u64>);

/// Fetches the remote manifest and streams the NDJSON files it references.
#[async_trait]
pub trait SubmitInputFetcher: Send + Sync {
    /// Fetches and parses the Bulk Export Manifest at `url`, applying the
    /// provider-supplied request headers and (when required) an acquired token.
    ///
    /// `encryption_key` carries the `fileEncryptionKey` descriptor: the submit
    /// spec has the Data Provider encrypt the manifest as well as the files it
    /// lists, so implementations decrypt the response before parsing it.
    ///
    /// `tenant` is the tenant the submission belongs to, the one any token
    /// is obtained for, and `owner` the client that owns the submission (see
    /// [`FileTokenProvider::token`]); the same holds for the other methods.
    async fn fetch_manifest(
        &self,
        tenant: &TenantId,
        owner: Option<&str>,
        url: &str,
        request_headers: &[(String, String)],
        oauth_metadata_urls: &[String],
        encryption_key: Option<&Value>,
    ) -> StorageResult<RemoteManifest>;

    /// Opens a streaming, line-buffered reader over the NDJSON file at `url`,
    /// with the file's total size in bytes when the source advertises one
    /// (`Content-Length`, or the decrypted length of a buffered JWE file).
    /// The size is what turns the status endpoint's progress into a real
    /// percentage; `None` degrades to count-only progress.
    ///
    /// Implementations apply `request_headers`, request `gzip` via `Accept-Encoding`
    /// and transparently decompress, and — when `requires_access_token` is true —
    /// attach a read-scoped bearer token. `encryption_key` carries the
    /// `fileEncryptionKey` descriptor for JWE-encrypted files.
    #[allow(clippy::too_many_arguments)]
    async fn open_file_stream(
        &self,
        tenant: &TenantId,
        owner: Option<&str>,
        url: &str,
        request_headers: &[(String, String)],
        requires_access_token: bool,
        oauth_metadata_urls: &[String],
        encryption_key: Option<&Value>,
    ) -> StorageResult<(Box<dyn AsyncBufRead + Send + Unpin>, Option<u64>)>;

    /// [`Self::open_file_stream`], together with the part of the call spent
    /// queued for a resource the process shares between submissions (the
    /// encrypted-file memory budget of the HTTP fetcher), whether the open
    /// succeeded or not. The worker leaves that time out of what a failed
    /// open costs the manifest (#3796). The default reports no such time.
    #[allow(clippy::too_many_arguments)]
    async fn open_file_stream_timed(
        &self,
        tenant: &TenantId,
        owner: Option<&str>,
        url: &str,
        request_headers: &[(String, String)],
        requires_access_token: bool,
        oauth_metadata_urls: &[String],
        encryption_key: Option<&Value>,
    ) -> (StorageResult<OpenedFile>, Duration) {
        let opened = self
            .open_file_stream(
                tenant,
                owner,
                url,
                request_headers,
                requires_access_token,
                oauth_metadata_urls,
                encryption_key,
            )
            .await;
        (opened, Duration::ZERO)
    }

    /// Returns the advertised size in bytes of the file at `url` without
    /// opening its body, or `None` when the source cannot cheaply say (no
    /// HEAD support, no `Content-Length`, or a JWE file whose decrypted
    /// length differs from the wire length).
    ///
    /// The worker calls this for every manifest file up front so the byte
    /// progress denominator is complete before ingestion starts — learned
    /// lazily per file, each newly opened file yanks the percentage
    /// backwards (#874). Best-effort: any `None` (the default) falls back
    /// to lazy accumulation.
    async fn file_size(
        &self,
        _tenant: &TenantId,
        _owner: Option<&str>,
        _url: &str,
        _request_headers: &[(String, String)],
        _requires_access_token: bool,
        _oauth_metadata_urls: &[String],
    ) -> StorageResult<Option<u64>> {
        Ok(None)
    }
}

pub use helios_observability::redact::redact_url;

/// Punctuation that ends a sentence rather than a URL. A message reads
/// `reading file {url}: {cause}`, and the `:` belongs to the message: without
/// this, redacting the URL swallowed it and the cause ran into the URL
/// (#1127). Everything after the `?` is replaced regardless, so keeping these
/// characters cannot leak a query.
const URL_TRAILING_PUNCTUATION: [char; 4] = [':', ',', ';', '.'];

/// Applies [`redact_url`] to every `http://` / `https://` URL embedded in
/// free text — an error message from an HTTP client, for instance, which
/// quotes the URL it failed on. A URL ends at whitespace, a quote, `<`, `>`
/// or `)`, and trailing [`URL_TRAILING_PUNCTUATION`] is left in the text.
///
/// Idempotent: re-redacting a message that already carries `?[redacted]`
/// leaves it, and the punctuation after it, unchanged — the worker redacts a
/// cause the fetcher had already redacted.
pub fn redact_urls_in(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let next = [rest.find("http://"), rest.find("https://")]
            .into_iter()
            .flatten()
            .min();
        let Some(start) = next else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..start]);
        let candidate = &rest[start..];
        let end = candidate
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')'))
            .unwrap_or(candidate.len());
        let url = candidate[..end].trim_end_matches(URL_TRAILING_PUNCTUATION);
        out.push_str(&redact_url(url));
        out.push_str(&candidate[url.len()..end]);
        rest = &candidate[end..];
    }
}

/// Renders an error together with its whole `source()` chain, redacting any
/// URL in it (#1127).
///
/// `Display` on an HTTP client error usually stops at the outermost layer —
/// `error decoding response body` — and drops the cause that matters
/// (`connection reset by peer`). Each layer is joined with `: `; a layer
/// whose text the previous one already contains is skipped, since some
/// errors repeat their source in their own message.
pub fn error_chain(err: &dyn std::error::Error) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut current: Option<&dyn std::error::Error> = Some(err);
    while let Some(e) = current {
        let text = e.to_string();
        if !parts
            .last()
            .is_some_and(|previous| previous.contains(&text))
        {
            parts.push(text);
        }
        current = e.source();
    }
    redact_urls_in(&parts.join(": "))
}

/// Exact names of the headers a caller may not put on a request the server
/// makes on its behalf, in lower case with `-` as the separator.
const REFUSED_OUTBOUND_HEADERS: [&str; 25] = [
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "te",
    "trailer",
    "upgrade",
    "forwarded",
    "x-forwarded",
    "x-host",
    "x-original-host",
    "x-real-ip",
    "x-client-ip",
    "true-client-ip",
    "x-cluster-client-ip",
    "cf-connecting-ip",
    "fastly-client-ip",
    "x-original-forwarded-for",
    "x-original-url",
    "x-rewrite-url",
    "x-original-method",
    "x-http-method-override",
    "x-http-method",
    "x-method-override",
];

/// Name prefixes refused the same way: every `Proxy-*`, `X-Forwarded-*` and
/// `X-Envoy-*` header.
const REFUSED_OUTBOUND_HEADER_PREFIXES: [&str; 3] = ["proxy-", "x-forwarded-", "x-envoy-"];

/// Whether a caller-supplied header name is never sent on a request the
/// server makes for that caller: a `$bulk-submit` `fileRequestHeader` or a
/// Subscription `channel.header`.
///
/// `Host` decides which backend answers on an origin that routes by it, so a
/// check made on the URL would judge one host while another answered.
/// `Content-Length` and `Transfer-Encoding` reframe the request, and
/// `Connection`, `Keep-Alive`, `TE`, `Trailer`, `Upgrade` and `Proxy-*` are
/// hop-by-hop. The forwarding headers (`Forwarded`, `X-Forwarded`,
/// `X-Forwarded-*`, `X-Host`, `X-Original-Host`, `X-Original-Forwarded-For`),
/// the client-address headers (`X-Real-IP`, `X-Client-IP`, `True-Client-IP`,
/// `X-Cluster-Client-IP`, `CF-Connecting-IP`, `Fastly-Client-IP`), the URL
/// and method rewrite headers (`X-Original-URL`, `X-Rewrite-URL`,
/// `X-Original-Method`, `X-HTTP-Method-Override`, `X-HTTP-Method`,
/// `X-Method-Override`) and every `X-Envoy-*` header change the host, client
/// address, path or method on a receiver whose proxy or framework trusts
/// them. Credentials (`Authorization`, API keys) are not refused.
///
/// The list names the spellings in common use and is not complete: a
/// receiver behind a proxy that trusts another header has to strip it there.
///
/// The name is trimmed and compared ASCII case-insensitively with `_` read
/// as `-`, as some gateways and CGI-style stacks treat the two alike. A
/// caller adds the names specific to its own request on top of this list.
pub fn is_refused_outbound_header(name: &str) -> bool {
    let name: String = name
        .trim()
        .chars()
        .map(|c| match c {
            '_' => '-',
            other => other.to_ascii_lowercase(),
        })
        .collect();
    REFUSED_OUTBOUND_HEADERS.contains(&name.as_str())
        || REFUSED_OUTBOUND_HEADER_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// Maps a submission to the stable [`ExportJobId`] used as the output-store key
/// for its status-manifest artifacts (so artifacts are grouped per submission and
/// cleanable via `ExportOutputStore::delete_job_outputs`).
///
/// The result is deterministic and filesystem/object-key safe regardless of the
/// (arbitrary) submitter / submission-id strings.
pub fn submission_output_job_id(id: &SubmissionId) -> ExportJobId {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    id.submitter.hash(&mut hasher);
    0u8.hash(&mut hasher); // separator to avoid ("ab","c") == ("a","bc")
    id.submission_id.hash(&mut hasher);
    ExportJobId::from_string(format!("submit-{:016x}", hasher.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outbound_routing_framing_and_forwarding_headers_are_refused() {
        for name in [
            "Host",
            "host",
            "HOST",
            " Host ",
            "Content-Length",
            "Transfer-Encoding",
            "Connection",
            "Keep-Alive",
            "TE",
            "Trailer",
            "Upgrade",
            "Proxy-Authorization",
            "proxy-connection",
            "PROXY-",
            "Forwarded",
            "forwarded",
            "X-Forwarded-Host",
            "x-forwarded-host",
            "X-FORWARDED-FOR",
            "X-Forwarded-Proto",
            "X-Forwarded-Port",
            "X-Forwarded-Prefix",
            "X-Forwarded-Server",
            " X-Forwarded-Host ",
            "X-Real-IP",
            "x-real-ip",
            "X-Original-URL",
            "x-original-url",
            "X-Rewrite-URL",
            "X-HTTP-Method-Override",
            "X-HTTP-Method",
            "X-Method-Override",
            "X-Forwarded",
            "X-Host",
            "X-Original-Host",
            "X-Original-Forwarded-For",
            "X-Client-IP",
            "True-Client-IP",
            "X-Cluster-Client-IP",
            "CF-Connecting-IP",
            "Fastly-Client-IP",
            "X-Original-Method",
            "X-Envoy-Original-Path",
            "x-envoy-external-address",
            "X_Forwarded_Host",
            "x_real_ip",
            "X_HTTP_Method_Override",
            "Content_Length",
            "Proxy_Authorization",
        ] {
            assert!(is_refused_outbound_header(name), "{name}");
        }
        for name in [
            "Authorization",
            "X-Api-Key",
            "X-Custom",
            "Accept",
            "Hostname",
            "Range",
            "If-Range",
            "Accept-Encoding",
            "X-Proxy-Hint",
            "Proxy",
            "X-Forward",
            "X-Hostname",
            "X-Envoy",
            "X-Client-ID",
            "X-Real-IP-Hint",
            "X-Original-URL-Hint",
            "Forwarded-For",
            "",
            "abcde\u{e9}",
            "prox\u{e9}-",
            "proxy\u{e9}-x",
            "x-forwarde\u{e9}-",
            "x-forwarded\u{e9}",
        ] {
            assert!(!is_refused_outbound_header(name), "{name}");
        }
    }

    #[test]
    fn every_listed_outbound_header_is_refused() {
        for name in REFUSED_OUTBOUND_HEADERS {
            assert!(is_refused_outbound_header(name), "{name}");
            assert!(
                is_refused_outbound_header(&name.to_ascii_uppercase()),
                "{name}"
            );
        }
        for prefix in REFUSED_OUTBOUND_HEADER_PREFIXES {
            assert!(
                is_refused_outbound_header(&format!("{prefix}x")),
                "{prefix}"
            );
        }
    }

    #[test]
    fn a_manifest_needs_an_output_array() {
        assert!(serde_json::from_str::<RemoteManifest>(r#"{"status":"ok"}"#).is_err());
        // An array is not read as the fields in order.
        for body in ["[false,[]]", "[false,[],[]]", "[[]]", "[]", "null", "\"x\""] {
            assert!(
                serde_json::from_str::<RemoteManifest>(body).is_err(),
                "{body}"
            );
        }
        let full: RemoteManifest = serde_json::from_str(
            r#"{"transactionTime":"2026-01-01T00:00:00Z","request":"https://p/$export",
                "requiresAccessToken":true,"error":[],"extension":{"x":1},
                "output":[{"type":"Patient","url":"https://p/a.ndjson","count":2}],
                "deleted":[{"url":"https://p/d.ndjson"}]}"#,
        )
        .unwrap();
        assert!(full.requires_access_token);
        assert_eq!(full.output[0].url, "https://p/a.ndjson");
        assert_eq!(full.output[0].count, Some(2));
        assert_eq!(full.deleted.len(), 1);
        let empty: RemoteManifest = serde_json::from_str(r#"{"output":[]}"#).unwrap();
        assert!(empty.output.is_empty());
        assert!(empty.deleted.is_empty());
        assert!(!empty.requires_access_token);
    }

    #[test]
    fn redact_urls_in_rewrites_every_embedded_url() {
        assert_eq!(
            redact_urls_in(
                "error sending request for url (https://h/f.ndjson?sig=abc): also http://u:p@g/x?y"
            ),
            "error sending request for url (https://h/f.ndjson?[redacted]): also http://[redacted]@g/x?[redacted]"
        );
        assert_eq!(redact_urls_in("no urls here"), "no urls here");
    }

    /// #1127: the `:` that separates a URL from the cause after it is part of
    /// the message, not of the URL, and redacting twice changes nothing.
    #[test]
    fn redact_urls_in_keeps_the_punctuation_after_a_url() {
        let once = redact_urls_in("reading file http://h/f.ndjson?sig=SECRET: connection reset");
        assert_eq!(
            once,
            "reading file http://h/f.ndjson?[redacted]: connection reset"
        );
        assert_eq!(redact_urls_in(&once), once);
        assert_eq!(
            redact_urls_in("fetched http://h/a?k=1, then http://h/b?k=2."),
            "fetched http://h/a?[redacted], then http://h/b?[redacted]."
        );
    }

    #[derive(Debug)]
    struct Layer(&'static str, Option<Box<Layer>>);
    impl std::fmt::Display for Layer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }
    impl std::error::Error for Layer {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.1
                .as_deref()
                .map(|l| l as &(dyn std::error::Error + 'static))
        }
    }

    #[test]
    fn error_chain_reaches_the_root_cause() {
        let err = Layer(
            "error decoding response body for url (https://h/f?sig=1)",
            Some(Box::new(Layer(
                "error reading a body from connection",
                Some(Box::new(Layer("connection reset by peer", None))),
            ))),
        );
        assert_eq!(
            error_chain(&err),
            "error decoding response body for url (https://h/f?[redacted]): \
             error reading a body from connection: connection reset by peer"
        );
    }

    #[test]
    fn error_chain_skips_a_layer_its_parent_already_quotes() {
        let err = Layer(
            "reading file: connection reset",
            Some(Box::new(Layer("connection reset", None))),
        );
        assert_eq!(error_chain(&err), "reading file: connection reset");
    }
}

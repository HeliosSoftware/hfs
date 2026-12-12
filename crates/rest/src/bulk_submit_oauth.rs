//! Outbound SMART Backend Services client for fetching protected provider files.
//!
//! Implements [`FileTokenProvider`]: discovers the token endpoint from the
//! provider's `oauthMetadataUrl` (`.well-known/smart-configuration`), builds an
//! `RS384`/`ES384` `private_key_jwt` client assertion, exchanges it for a
//! short-lived access token via the `client_credentials` grant, and caches the
//! token per `(tenant, token_endpoint, scope)`.
//!
//! **Scope:** per the Bulk Data Submit spec, file-retrieval tokens are scoped to
//! *read the resource types in the manifest* (e.g. `system/*.rs`) — **never** the
//! `system/bulk-submit` operation scope used for HFS's own endpoints.
//!
//! **Destinations:** the metadata URL, the manifest URL and every file URL come
//! from the submitter, so a token is only ever presented to the origin of the
//! token endpoint that issued it, or to an origin the operator named as a
//! destination of that token endpoint's origin in
//! `HFS_BULK_SUBMIT_TRUSTED_PROVIDERS` ([`TrustedProviders`]): a token issued
//! by one listed provider is never sent to another's. When that list is set,
//! discovery and the token request themselves are confined to its provider
//! origins: an origin named only as a destination serves files and is neither
//! a metadata origin nor a token endpoint.
//!
//! **Tenants:** HFS uses its client identity only for a submission whose
//! tenant the operator mapped, in `HFS_BULK_SUBMIT_PROVIDER_TENANTS`
//! ([`ProviderTenants`]), to the location of the metadata URL, of the token
//! endpoint and of the URL the token is attached to; with no mapping, no
//! submission obtains a token.
//!
//! **Clients:** at a location the operator restricted to listed clients in
//! `HFS_BULK_SUBMIT_PROVIDER_CLIENTS` ([`ProviderClients`], #3249), HFS uses
//! its client identity only for a submission owned by one of them.
//!
//! **Redirects:** the client follows none by itself. A redirect answered by
//! the token endpoint is an error, so the signed client assertion is posted
//! only to the endpoint it was minted for. A redirect of the metadata GET is
//! followed hop by hop, and only to a URL that passes the same checks as the
//! `oauthMetadataUrl` itself, the tenant mapping included.
//!
//! The file fetcher's clients do follow redirects. The tenant mapping and the
//! client list are checked for the URL a token is requested for, not for a
//! redirect of that request, so the clients that send the token follow no
//! hop the token would travel on: one within the host and port it redirects
//! from (#3733).
//!
//! **Response size:** a metadata document or a token response larger than
//! 1 MiB is not read past that size, and no token is obtained.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use helios_persistence::core::bulk_submit_input::{error_chain, redact_url};
use helios_persistence::core::{FileTokenError, FileTokenProvider};
use helios_persistence::tenant::TenantId;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::response_body::{ReadError, read_limited};

/// Largest authorization server metadata document read, in bytes.
const MAX_METADATA_BYTES: u64 = 1024 * 1024;

/// Largest token response read, in bytes.
const MAX_TOKEN_RESPONSE_BYTES: u64 = 1024 * 1024;

/// Reads a 2xx response body of at most `limit` bytes as JSON. `what` names
/// the body in the error.
async fn read_json_body(
    resp: reqwest::Response,
    limit: u64,
    what: &str,
) -> Result<Value, FileTokenError> {
    let body = read_limited(resp, limit).await.map_err(|e| {
        FileTokenError::Unavailable(match e {
            ReadError::TooLarge { limit } => {
                format!("{what} is larger than the {limit}-byte limit")
            }
            ReadError::Transfer(e) => format!("{what} could not be read: {}", e.without_url()),
        })
    })?;
    serde_json::from_slice(&body)
        .map_err(|e| FileTokenError::Unavailable(format!("{what} is not JSON: {e}")))
}

/// Bounds on the metadata GET and the token POST, so a provider that accepts
/// the connection and never answers cannot hold a submit worker slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientTimeouts {
    /// Establishing the connection.
    pub connect: Duration,
    /// Idle time allowed between two reads of a response.
    pub read: Duration,
    /// The whole request, start to finish.
    pub total: Duration,
}

impl Default for ClientTimeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(10),
            read: Duration::from_secs(30),
            total: Duration::from_secs(60),
        }
    }
}

/// Longest lifetime honoured for a provider-issued token, whatever its
/// `expires_in` says: the value is the provider's to choose, so it bounds
/// the cache entry, never the arithmetic.
const MAX_TOKEN_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a token is served from the cache: `expires_in` less a 30 s
/// refresh margin, at least 1 s, at most [`MAX_TOKEN_TTL`].
fn token_ttl(expires_in: u64) -> Duration {
    Duration::from_secs(expires_in.saturating_sub(30).max(1)).min(MAX_TOKEN_TTL)
}

/// Origins (`scheme://host[:port]`) the operator trusts as bulk-submit Data
/// Providers: the only origins `$bulk-submit` fetches from at all (the
/// `manifestUrl`, the `oauthMetadataUrl`, every manifest output URL and
/// every redirect) and where HFS presents its client assertion. Parsed from
/// `HFS_BULK_SUBMIT_TRUSTED_PROVIDERS`.
///
/// An entry is a bare origin, or `provider=>destination1|destination2`: the
/// origin of a provider's token endpoint followed by the origins that may
/// receive the tokens it issues. Every origin named either way is listed and
/// may be fetched from. A token is sent only to the origin of the token
/// endpoint that issued it and to the destinations named for that origin, so
/// listing a second provider, or another provider's file host, does not widen
/// where the first one's tokens go.
///
/// Only a provider origin (a bare entry, or the left of `=>`) may serve the
/// `oauthMetadataUrl` or be a token endpoint. An origin named only on the
/// right of `=>` is a file host: it is never sent the client assertion.
///
/// Empty (the default) lets the submitter name any origin except a loopback,
/// private or link-local address (see [`crate::bulk_submit_egress`]; allowed
/// with `HFS_BULK_SUBMIT_ALLOW_PRIVATE_NETWORKS`), and confines a token to
/// the origin of the token endpoint that issued it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrustedProviders {
    /// Every listed origin: what `$bulk-submit` may fetch from.
    origins: Vec<String>,
    /// The origins listed bare or on the left of `=>`: where metadata may be
    /// read and the client assertion presented.
    providers: Vec<String>,
    /// Per token endpoint origin, the other origins its tokens may be sent to.
    destinations: Vec<(String, Vec<String>)>,
    /// With no origin listed, whether requests may reach loopback, private
    /// and link-local addresses.
    private_networks: bool,
}

/// Why a URL outside a configured list was refused, after the URL itself.
const NOT_LISTED: &str =
    "is not at a trusted Data Provider origin; list it in HFS_BULK_SUBMIT_TRUSTED_PROVIDERS";

/// Why a URL at a listed origin was refused as a metadata URL or token
/// endpoint, after the URL itself.
const DESTINATION_ONLY: &str = "is at an origin HFS_BULK_SUBMIT_TRUSTED_PROVIDERS names only as a destination of \
     another origin's tokens; list that origin by itself, or on the left of `=>`, to use it as \
     an authorization server";

/// Redirect hops followed, as reqwest's default policy allows.
const MAX_REDIRECTS: usize = 10;

/// Why a redirect of a request that carries the access token was not
/// followed, in the transport error of that request.
const TOKEN_REDIRECT: &str = "redirected to a URL on the host that was sent the access token; \
     a request that carries the token is not redirected within one host and port";

/// Reduces a configured entry to its origin. The entry must be an absolute
/// URL with a host and nothing after it: a path, query or fragment is
/// refused rather than silently widened to the whole origin.
fn parse_origin(entry: &str) -> Result<String, String> {
    let url =
        reqwest::Url::parse(entry).map_err(|_| format!("'{entry}' is not an absolute URL"))?;
    if !url.origin().is_tuple() {
        return Err(format!("'{entry}' has no host"));
    }
    if !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some() {
        return Err(format!(
            "'{entry}' names more than an origin; list only scheme://host[:port]"
        ));
    }
    Ok(url.origin().ascii_serialization())
}

impl TrustedProviders {
    /// Parses `origin` and `provider=>destination1|destination2` entries.
    /// Each origin must be an absolute URL with a host and nothing after it:
    /// a path, query or fragment is refused rather than silently widened to
    /// the whole origin. An entry with `=>` must name at least one
    /// destination; a provider named by several entries is bound to the
    /// destinations of all of them.
    pub fn parse<S: AsRef<str>>(entries: impl IntoIterator<Item = S>) -> Result<Self, String> {
        let mut origins: Vec<String> = Vec::new();
        let mut providers: Vec<String> = Vec::new();
        let mut destinations: Vec<(String, Vec<String>)> = Vec::new();
        for entry in entries {
            let entry = entry.as_ref().trim();
            if entry.is_empty() {
                continue;
            }
            let (provider, named) = match entry.split_once("=>") {
                Some((provider, named)) => (provider.trim(), Some(named)),
                None => (entry, None),
            };
            let provider = parse_origin(provider)?;
            if !origins.contains(&provider) {
                origins.push(provider.clone());
            }
            if !providers.contains(&provider) {
                providers.push(provider.clone());
            }
            let Some(named) = named else {
                continue;
            };
            let mut bound = Vec::new();
            for destination in named.split('|').map(str::trim).filter(|d| !d.is_empty()) {
                bound.push(parse_origin(destination)?);
            }
            if bound.is_empty() {
                return Err(format!("'{entry}' names no destination after '=>'"));
            }
            let index = match destinations.iter().position(|(p, _)| *p == provider) {
                Some(index) => index,
                None => {
                    destinations.push((provider, Vec::new()));
                    destinations.len() - 1
                }
            };
            for destination in bound {
                if !origins.contains(&destination) {
                    origins.push(destination.clone());
                }
                if !destinations[index].1.contains(&destination) {
                    destinations[index].1.push(destination);
                }
            }
        }
        Ok(Self {
            origins,
            providers,
            destinations,
            private_networks: false,
        })
    }

    /// Lets requests reach loopback, private and link-local addresses while
    /// no origin is listed (`HFS_BULK_SUBMIT_ALLOW_PRIVATE_NETWORKS`): local
    /// development, CI fixtures, and providers inside the operator's network.
    pub fn allowing_private_networks(mut self, allowed: bool) -> Self {
        self.private_networks = allowed;
        self
    }

    /// `true` when no origin is listed.
    pub fn is_empty(&self) -> bool {
        self.origins.is_empty()
    }

    /// Whether `origin` is listed, bare or on either side of a `=>` entry.
    pub fn contains(&self, origin: &str) -> bool {
        self.origins.iter().any(|o| o == origin)
    }

    /// Every listed origin, bare or on either side of a `=>` entry.
    pub fn origins(&self) -> impl Iterator<Item = &str> {
        self.origins.iter().map(String::as_str)
    }

    /// Whether `origin` is listed bare or on the left of a `=>` entry: an
    /// origin that may serve the `oauthMetadataUrl` and be a token endpoint.
    /// An origin named only as a destination is not one.
    pub fn is_provider(&self, origin: &str) -> bool {
        self.providers.iter().any(|o| o == origin)
    }

    /// The origins listed bare or on the left of a `=>` entry, without those
    /// named only as a destination.
    pub fn providers(&self) -> impl Iterator<Item = &str> {
        self.providers.iter().map(String::as_str)
    }

    /// Whether a token issued by the token endpoint at `token_origin` may be
    /// attached to a request for `destination` (both origins): the token
    /// endpoint's own origin, or a destination named for it in a `=>` entry.
    /// Being listed is not enough, so one provider's token is never sent to
    /// another listed provider or to that provider's file host.
    pub fn sends_token(&self, token_origin: &str, destination: &str) -> bool {
        token_origin == destination
            || self.destinations.iter().any(|(provider, bound)| {
                provider == token_origin && bound.iter().any(|d| d == destination)
            })
    }

    /// Whether the address rules of [`crate::bulk_submit_egress`] apply: no
    /// origin is listed and private networks are not allowed.
    fn guards_addresses(&self) -> bool {
        self.is_empty() && !self.private_networks
    }

    /// Why `$bulk-submit` may not send a request to `url`, or `None` when it
    /// may. With a list configured only a listed origin is permitted, and a
    /// URL without an origin (an opaque scheme) never is. Without one any
    /// origin is, except a literal loopback, private or link-local address
    /// while private networks are not allowed; a name that resolves to one
    /// is refused when the client connects.
    pub fn refusal(&self, url: &str) -> Option<&'static str> {
        if !self.is_empty() {
            let listed = origin_of(url).is_some_and(|origin| self.contains(&origin));
            return (!listed).then_some(NOT_LISTED);
        }
        let blocked = self.guards_addresses()
            && reqwest::Url::parse(url)
                .is_ok_and(|url| crate::bulk_submit_egress::url_is_blocked(&url));
        blocked.then_some(crate::bulk_submit_egress::REFUSED_DESTINATION)
    }

    /// Why `url` may not serve the `oauthMetadataUrl` or be a token endpoint,
    /// or `None` when it may: [`Self::refusal`], and with a list configured
    /// an origin named only as a destination of another origin's tokens.
    pub fn provider_refusal(&self, url: &str) -> Option<&'static str> {
        if let Some(reason) = self.refusal(url) {
            return Some(reason);
        }
        if self.is_empty() {
            return None;
        }
        let provider = origin_of(url).is_some_and(|origin| self.is_provider(&origin));
        (!provider).then_some(DESTINATION_ONLY)
    }

    /// Whether the address rules apply and the process environment names a
    /// proxy. The client then hands a DNS name to the proxy unresolved, so a
    /// name is checked by [`Self::resolved_refusal`] instead, and what the
    /// proxy resolves it to is the proxy's to refuse.
    pub fn names_are_resolved_by_a_proxy(&self) -> bool {
        self.guards_addresses() && !crate::bulk_submit_egress::ProxyHosts::from_env().is_empty()
    }

    /// Why a request to `url` may not be handed to a proxy, or `None` when
    /// it may: with the address rules in force and a proxy set, the host is a
    /// DNS name with a loopback, private or link-local address among those
    /// it resolves to. Without a proxy the client's own resolver refuses such a
    /// name when it connects, and this is `None`.
    pub(crate) async fn resolved_refusal(&self, url: &str) -> Option<&'static str> {
        self.resolved_refusal_when(self.names_are_resolved_by_a_proxy(), url)
            .await
    }

    async fn resolved_refusal_when(&self, proxied: bool, url: &str) -> Option<&'static str> {
        if !proxied || !self.guards_addresses() {
            return None;
        }
        let url = reqwest::Url::parse(url).ok()?;
        let name = crate::bulk_submit_egress::dns_name(&url)?;
        crate::bulk_submit_egress::name_resolves_inward(name)
            .await
            .then_some(crate::bulk_submit_egress::REFUSED_DESTINATION)
    }

    /// Whether `$bulk-submit` may send a request to `url` (see [`Self::refusal`]).
    pub fn permits_url(&self, url: &str) -> bool {
        self.refusal(url).is_none()
    }

    /// A client builder for `$bulk-submit` requests, with the redirect policy
    /// below and, while the address rules apply, a resolver that drops
    /// loopback, private and link-local addresses for every host but that of
    /// a proxy named in the environment. Both the file fetcher and the OAuth
    /// client start from it.
    pub(crate) fn client_builder(&self) -> reqwest::ClientBuilder {
        let builder = reqwest::Client::builder().redirect(self.redirect_policy());
        if self.guards_addresses() {
            builder.dns_resolver(Arc::new(
                crate::bulk_submit_egress::PublicOnlyResolver::new(
                    crate::bulk_submit_egress::ProxyHosts::from_env(),
                ),
            ))
        } else {
            builder
        }
    }

    /// The redirect policy of a client that sends `$bulk-submit` requests: a
    /// hop is followed only to a URL [`Self::permits_url`] accepts, so the
    /// manifest and file GETs neither leave the listed origins nor reach a
    /// literal private address by way of a redirect. (The OAuth client
    /// follows no redirect by itself; it applies the same rules to each hop
    /// of the metadata GET.) With a proxy
    /// set and the address rules in force, a hop to a host not yet visited
    /// whose name resolves to any private address is not followed either.
    /// With no list and private networks allowed, reqwest's default policy
    /// applies.
    pub(crate) fn redirect_policy(&self) -> reqwest::redirect::Policy {
        self.redirect_policy_when(self.names_are_resolved_by_a_proxy(), false)
    }

    /// [`Self::redirect_policy`] for a client whose requests carry the
    /// file-retrieval token (#3733). The token source admits the URL a token
    /// is requested for, by tenant and by client; it never sees where a
    /// redirect leads. So a hop the client would send the token on is not
    /// followed: one to the host and port of the URL it redirects from
    /// ([`hop_keeps_authorization`]). A hop to another host or port is
    /// followed as before, without the token.
    pub(crate) fn token_redirect_policy(&self) -> reqwest::redirect::Policy {
        self.redirect_policy_when(self.names_are_resolved_by_a_proxy(), true)
    }

    fn redirect_policy_when(
        &self,
        proxied: bool,
        carries_token: bool,
    ) -> reqwest::redirect::Policy {
        if !carries_token && self.is_empty() && !self.guards_addresses() {
            return reqwest::redirect::Policy::default();
        }
        let trusted = self.clone();
        reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= MAX_REDIRECTS {
                return attempt.error("too many redirects");
            }
            if carries_token && hop_keeps_authorization(&attempt) {
                return attempt.error(TOKEN_REDIRECT);
            }
            match trusted.refusal(attempt.url().as_str()) {
                None if proxied && hop_resolves_inward(&attempt) => attempt.error(format!(
                    "redirected to a URL that {}",
                    crate::bulk_submit_egress::REFUSED_DESTINATION
                )),
                None => attempt.follow(),
                Some(_) if !trusted.is_empty() => attempt.error(
                    "redirected to an origin not listed in HFS_BULK_SUBMIT_TRUSTED_PROVIDERS",
                ),
                Some(reason) => attempt.error(format!("redirected to a URL that {reason}")),
            }
        })
    }

    /// [`Self::require`], and with a proxy set a name that resolves to any
    /// private address as well (see [`Self::resolved_refusal`]).
    async fn require_resolved(&self, origin: &str) -> Result<(), FileTokenError> {
        self.require(origin)?;
        match self.resolved_refusal(origin).await {
            None => Ok(()),
            Some(reason) => Err(FileTokenError::Unavailable(format!("{origin} {reason}"))),
        }
    }

    /// Refuses an origin that a configured list does not name as a provider
    /// (unlisted, or named only as a destination), or, without a list, a
    /// literal private address.
    fn require(&self, origin: &str) -> Result<(), FileTokenError> {
        match self.provider_refusal(origin) {
            None => Ok(()),
            Some(_) if !self.is_empty() => Err(FileTokenError::UntrustedProvider {
                origin: origin.to_string(),
            }),
            Some(reason) => Err(FileTokenError::Unavailable(format!("{origin} {reason}"))),
        }
    }
}

/// One configured Data Provider location: an origin, or an origin and a path
/// prefix under it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProviderLocation {
    origin: String,
    /// Path prefix without a trailing slash; empty covers the whole origin.
    path: String,
}

impl std::fmt::Display for ProviderLocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{}", self.origin, self.path)
    }
}

impl ProviderLocation {
    /// Parses `scheme://host[:port]` or `scheme://host[:port]/path`. A query
    /// or fragment is refused, and so is a path with an encoded separator, a
    /// `;` or an encoded percent sign, which no URL would be matched against.
    fn parse(entry: &str) -> Result<Self, String> {
        let url =
            reqwest::Url::parse(entry).map_err(|_| format!("'{entry}' is not an absolute URL"))?;
        if !url.origin().is_tuple() {
            return Err(format!("'{entry}' has no host"));
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(format!(
                "'{entry}' has a query or fragment; list scheme://host[:port] or \
                 scheme://host[:port]/path"
            ));
        }
        let path = url.path().trim_end_matches('/');
        if has_encoded_separator(path) {
            return Err(format!(
                "'{entry}' has a percent-encoded slash or backslash in its path"
            ));
        }
        if has_path_parameter_or_encoded_percent(path) {
            return Err(format!(
                "'{entry}' has a ';' or a percent-encoded percent sign (%25) in its path"
            ));
        }
        Ok(Self {
            origin: url.origin().ascii_serialization(),
            path: path.to_string(),
        })
    }

    /// Whether `url` is at this location: the same origin and, when a path
    /// prefix is configured, a path equal to it or below it by whole
    /// segments. A path with a percent-encoded slash or backslash, a `;` or
    /// a percent-encoded percent sign is never below a prefix, since the
    /// server it is sent to may read it as another path (#3770). An
    /// origin-only location covers such a path like any other.
    fn covers(&self, url: &reqwest::Url) -> bool {
        if url.origin().ascii_serialization() != self.origin {
            return false;
        }
        if self.path.is_empty() {
            return true;
        }
        let path = url.path();
        !has_encoded_separator(path)
            && !has_path_parameter_or_encoded_percent(path)
            && path
                .strip_prefix(self.path.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }

    /// The path prefix as [`path_readings`] reads a URL path, for matching
    /// one of its readings; empty for an origin-only location.
    fn path_reading(&self) -> String {
        if self.path.is_empty() {
            String::new()
        } else {
            normalize_path_once(&self.path).to_lowercase()
        }
    }
}

/// The paths a Data Provider might serve for the URL path `path`: as
/// written, then decoded once, twice and so on until decoding changes
/// nothing (at most four times), each with backslashes read as slashes, `;`
/// parameters dropped, empty and `.` segments removed, `..` segments
/// applied, and in lower case. Used where missing a reading would fail open
/// ([`ProviderClients`]).
fn path_readings(path: &str) -> Vec<String> {
    let mut readings = vec![resolve_segments(path).to_lowercase()];
    let mut current = path.to_string();
    for _ in 0..4 {
        let next = normalize_path_once(&current);
        let reading = next.to_lowercase();
        if !readings.contains(&reading) {
            readings.push(reading);
        }
        if next == current {
            break;
        }
        current = next;
    }
    readings
}

/// Percent-decodes `path` once and resolves its segments
/// ([`resolve_segments`]).
fn normalize_path_once(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            decoded.push((high * 16 + low) as u8);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    resolve_segments(&String::from_utf8_lossy(&decoded))
}

/// Resolves the segments of a path without decoding it: `/` and `\` both
/// separate, a segment's `;` parameters are dropped, empty and `.` segments
/// are removed and `..` removes the segment before it. Returns `/` for an
/// empty result and never a trailing slash.
fn resolve_segments(path: &str) -> String {
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split(['/', '\\']) {
        match segment.split(';').next().unwrap_or_default() {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            segment => segments.push(segment),
        }
    }
    if segments.is_empty() {
        return "/".to_string();
    }
    segments.iter().fold(String::new(), |mut out, segment| {
        out.push('/');
        out.push_str(segment);
        out
    })
}

/// Whether the path reading `reading` is at or below the location reading
/// `prefix` by whole segments; an empty prefix (an origin-only location)
/// covers every reading.
fn reading_is_below(reading: &str, prefix: &str) -> bool {
    prefix.is_empty()
        || reading
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Whether a URL path carries a percent-encoded `/` or `\`.
fn has_encoded_separator(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    path.contains("%2f") || path.contains("%5c")
}

/// Parses `location=name1|name2` entries into each location and the names
/// bound to it. The location is an origin with an optional path prefix
/// ([`ProviderLocation::parse`]); an entry with no `=` is refused as not
/// `form`, and one naming no `noun` is refused too. A location listed twice
/// is bound to the names of both entries.
fn parse_location_bindings<S: AsRef<str>>(
    entries: impl IntoIterator<Item = S>,
    form: &str,
    noun: &str,
) -> Result<Vec<(ProviderLocation, Vec<String>)>, String> {
    let mut bindings: Vec<(ProviderLocation, Vec<String>)> = Vec::new();
    for entry in entries {
        let entry = entry.as_ref().trim();
        if entry.is_empty() {
            continue;
        }
        let (location, names) = entry
            .split_once('=')
            .ok_or_else(|| format!("'{entry}' is not {form}"))?;
        let location = ProviderLocation::parse(location.trim())?;
        let names: Vec<String> = names
            .split('|')
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(String::from)
            .collect();
        if names.is_empty() {
            return Err(format!("'{entry}' names no {noun}"));
        }
        match bindings.iter_mut().find(|(listed, _)| *listed == location) {
            Some((_, listed)) => {
                for name in names {
                    if !listed.contains(&name) {
                        listed.push(name);
                    }
                }
            }
            None => bindings.push((location, names)),
        }
    }
    Ok(bindings)
}

/// Whether the client sends the `Authorization` header of the request on a
/// redirect hop. reqwest decides each hop from the request's own headers and
/// drops the header only when the hop leaves the host or port of the URL it
/// redirects from, so a hop within one host carries it even after an earlier
/// hop to another host went without.
fn hop_keeps_authorization(attempt: &reqwest::redirect::Attempt<'_>) -> bool {
    let next = attempt.url();
    attempt.previous().last().is_some_and(|from| {
        from.host_str() == next.host_str()
            && from.port_or_known_default() == next.port_or_known_default()
    })
}

/// Whether a URL path carries a `;` or a percent-encoded percent sign
/// (`%25`). A server that strips path parameters reads `..;/` as `../`,
/// and one that decodes twice reads `%252f` as `/`.
fn has_path_parameter_or_encoded_percent(path: &str) -> bool {
    path.contains(';') || path.contains("%25")
}

/// Whether a redirect leads to a host no earlier hop of the request visited
/// and whose name resolves to any private address. The policy cannot
/// await, so the lookup blocks the calling thread, for a bounded time.
fn hop_resolves_inward(attempt: &reqwest::redirect::Attempt<'_>) -> bool {
    let Some(name) = crate::bulk_submit_egress::dns_name(attempt.url()) else {
        return false;
    };
    let visited = attempt
        .previous()
        .iter()
        .any(|earlier| earlier.host_str() == Some(name));
    !visited && crate::bulk_submit_egress::name_resolves_inward_blocking(name)
}

/// The Data Providers each tenant may have HFS fetch from with its outbound
/// client identity (`HFS_BULK_SUBMIT_CLIENT_ID` and its key). Parsed from
/// `HFS_BULK_SUBMIT_PROVIDER_TENANTS`, one `location=tenant1|tenant2` entry
/// per provider location, where the location is `scheme://host[:port]`, or
/// that origin followed by a path prefix (`https://ehr.example/org-a`) when
/// several providers share one origin.
///
/// Every URL HFS uses its identity for must be at a location mapped to the
/// submission's tenant: the `oauthMetadataUrl`, the token endpoint the
/// metadata names, and each URL the token is attached to (the `manifestUrl`
/// and the manifest's output URLs; a redirect of such a request never
/// carries the token, #3733). A provider whose authorization server
/// and data sit at different locations is listed under each. An origin-only
/// entry for an authorization server that several providers share therefore
/// grants its tenants nothing at those providers' data locations.
///
/// The submitter names the provider, so without this mapping any caller
/// allowed to kick off `$bulk-submit` could have HFS present its identity at
/// any provider and ingest what that provider releases to HFS into the
/// caller's tenant. Empty (the default) maps no provider: no submission
/// obtains a token until the operator maps one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderTenants {
    bindings: Vec<(ProviderLocation, Vec<String>)>,
}

impl ProviderTenants {
    /// Parses `location=tenant1|tenant2` entries. The location is an origin
    /// with an optional path prefix; a query or fragment is refused, and so
    /// is an entry naming no tenant. A location listed twice is bound to the
    /// tenants of both entries.
    pub fn parse<S: AsRef<str>>(entries: impl IntoIterator<Item = S>) -> Result<Self, String> {
        Ok(Self {
            bindings: parse_location_bindings(entries, "origin=tenant1|tenant2", "tenant")?,
        })
    }

    /// `true` when no provider is mapped.
    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }

    /// Whether `tenant` may have HFS use its outbound identity for `url`: a
    /// location mapped to the tenant covers it. A bare origin is a URL at
    /// that origin's root.
    pub fn permits(&self, url: &str, tenant: &str) -> bool {
        let Ok(url) = reqwest::Url::parse(url) else {
            return false;
        };
        self.bindings
            .iter()
            .any(|(location, tenants)| location.covers(&url) && tenants.iter().any(|t| t == tenant))
    }

    /// Why a submission of `tenant` may not have HFS use its identity for
    /// `url`, or `None` when it may.
    pub fn refusal(&self, url: &str, tenant: &str) -> Option<String> {
        if self.permits(url, tenant) {
            return None;
        }
        match origin_of(url) {
            Some(origin) => Some(format!(
                "names {origin}, which is not a Data Provider of tenant '{tenant}': the server \
                 operator maps providers to tenants in HFS_BULK_SUBMIT_PROVIDER_TENANTS \
                 ({origin}={tenant})"
            )),
            None => Some("has no origin".to_string()),
        }
    }

    /// Refuses `url` unless a location mapped to `tenant` covers it. The
    /// error names the origin of `url`.
    fn require(&self, url: &str, tenant: &TenantId) -> Result<(), FileTokenError> {
        if self.permits(url, tenant.as_str()) {
            Ok(())
        } else {
            Err(FileTokenError::UnboundProvider {
                origin: origin_of(url).unwrap_or_else(|| redact_url(url)),
                tenant: tenant.as_str().to_string(),
            })
        }
    }
}

/// The Data Provider locations at which the operator lets HFS use its
/// outbound client identity only on behalf of listed clients. Parsed from
/// `HFS_BULK_SUBMIT_PROVIDER_CLIENTS`, one `location=client1|client2` entry
/// per location (#3249). A location is written and matched as in
/// [`ProviderTenants`]; a client is the access token's `sub`, byte for byte,
/// the identity HFS records as the submission's owner.
///
/// This narrows [`ProviderTenants`], it does not replace it: a URL must be
/// at a location mapped to the submission's tenant there, and, when a
/// location listed here covers it, the submission's client must be listed
/// for that location as well. When several listed locations cover a URL
/// (an origin and a path under it), the one with the longest path decides.
/// A location no entry covers is not restricted to any client. With
/// authentication disabled there is no client, so a restricted location
/// admits no submission.
///
/// Without it, every client of a mapped tenant could name any provider
/// mapped to that tenant and have what that provider releases to HFS
/// ingested under a submission it owns. Empty (the default) restricts no
/// location.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderClients {
    bindings: Vec<(ProviderLocation, Vec<String>)>,
}

impl ProviderClients {
    /// Parses `location=client1|client2` entries. The location is an origin
    /// with an optional path prefix; a query or fragment is refused, and so
    /// is an entry naming no client. A location listed twice admits the
    /// clients of both entries.
    pub fn parse<S: AsRef<str>>(entries: impl IntoIterator<Item = S>) -> Result<Self, String> {
        Ok(Self {
            bindings: parse_location_bindings(entries, "location=client1|client2", "client")?,
        })
    }

    /// `true` when no location is restricted to clients.
    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }

    /// The location that refuses `client` at `url`, or `None` when no listed
    /// location covers `url` or every one that decides lists `client`.
    ///
    /// Unlike [`ProviderTenants`], where a URL no location covers is refused,
    /// a URL no location covers is unrestricted here, so matching must not
    /// miss a URL the provider serves from a restricted path. The path is
    /// therefore read every way a lenient server might read it
    /// ([`path_readings`]: percent-decoded once or more, with empty and dot
    /// segments, `;` parameters and backslashes resolved, in any case), and
    /// for each reading the most specific listed location of the URL's
    /// origin that covers it must list `client`. A URL that does not parse
    /// is covered by no location; [`ProviderTenants`] refuses it.
    fn refusing_location(&self, url: &str, client: Option<&str>) -> Option<&ProviderLocation> {
        let url = reqwest::Url::parse(url).ok()?;
        let origin = url.origin().ascii_serialization();
        let same_origin: Vec<_> = self
            .bindings
            .iter()
            .filter(|(location, _)| location.origin == origin)
            .map(|(location, clients)| (location, location.path_reading(), clients))
            .collect();
        if same_origin.is_empty() {
            return None;
        }
        let listed = |clients: &Vec<String>| {
            client.is_some_and(|client| clients.iter().any(|c| c == client))
        };
        path_readings(url.path()).iter().find_map(|reading| {
            let (location, _, clients) = same_origin
                .iter()
                .filter(|(_, prefix, _)| reading_is_below(reading, prefix))
                .max_by_key(|(_, prefix, _)| prefix.len())?;
            (!listed(clients)).then_some(*location)
        })
    }

    /// Whether HFS may use its outbound identity for `url` on behalf of
    /// `client` (`None`: no authenticated client, or no recorded owner).
    pub fn permits(&self, url: &str, client: Option<&str>) -> bool {
        self.refusing_location(url, client).is_none()
    }

    /// Why HFS may not use its identity for `url` on behalf of `client`, or
    /// `None` when it may. The reason names the restricted location, never
    /// the clients it lists.
    pub fn refusal(&self, url: &str, client: Option<&str>) -> Option<String> {
        let location = self.refusing_location(url, client)?;
        Some(match client {
            Some(client) => format!(
                "is at {location}, which the server operator restricts to listed clients, and \
                 client '{client}' is not one of them: the operator lists the clients of each \
                 Data Provider in HFS_BULK_SUBMIT_PROVIDER_CLIENTS ({location}={client})"
            ),
            None => format!(
                "is at {location}, which the server operator restricts to the clients listed \
                 in HFS_BULK_SUBMIT_PROVIDER_CLIENTS, and the request has no authenticated \
                 client"
            ),
        })
    }

    /// Refuses `url` when a restricted location covering it does not list
    /// `client`. The error names that location.
    fn require(&self, url: &str, client: Option<&str>) -> Result<(), FileTokenError> {
        match self.refusing_location(url, client) {
            None => Ok(()),
            Some(location) => Err(FileTokenError::UnboundClient {
                location: location.to_string(),
                client: client.map(str::to_string),
            }),
        }
    }
}

/// The `scheme://host[:port]` of an absolute URL, or `None` when it has no
/// host (an opaque origin such as `data:`), the form every comparison here
/// is made on.
pub(crate) fn origin_of(url: &str) -> Option<String> {
    let origin = reqwest::Url::parse(url).ok()?.origin();
    origin.is_tuple().then(|| origin.ascii_serialization())
}

/// Why a request the OAuth client sent failed. A host that resolved only to
/// private addresses reads like any other transport failure, so the text
/// does not say which names exist; that refusal is logged at `warn`.
fn send_failure(what: &str, shown: &str, error: &reqwest::Error) -> String {
    if crate::bulk_submit_egress::is_blocked_resolution(error) {
        tracing::warn!(
            request = what,
            url = %shown,
            error = %error_chain(error),
            "bulk-submit OAuth request refused: the host resolved only to addresses that are not permitted destinations"
        );
    }
    format!("{what} {shown} failed: {error}")
}

/// Where a response redirects the request to: its `Location`, resolved
/// against the URL that was requested, when the status is one a client
/// follows (301, 302, 303, 307 or 308). `None` for any other response and
/// for a redirect without a usable `Location`.
fn redirect_target(resp: &reqwest::Response) -> Option<reqwest::Url> {
    if !matches!(resp.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    let location = resp
        .headers()
        .get(reqwest::header::LOCATION)?
        .to_str()
        .ok()?;
    resp.url().join(location).ok()
}

/// Acquires read-scoped bearer tokens via SMART Backend Services `client_credentials`.
pub struct JwtClientCredentialsTokenProvider {
    client: reqwest::Client,
    client_id: String,
    signing_alg: Algorithm,
    encoding_key: EncodingKey,
    /// RFC 7638 thumbprint of the public key, used as `kid` in assertion headers.
    kid: Option<String>,
    trusted_providers: TrustedProviders,
    provider_tenants: ProviderTenants,
    provider_clients: ProviderClients,
    /// Cache of `(tenant, token_endpoint, scope) -> (token, expiry)`: a
    /// token obtained for one tenant's submission never serves another's.
    cache: Mutex<HashMap<TokenKey, (String, Instant)>>,
}

/// A cached token is keyed by `(tenant, token_endpoint, scope)`.
type TokenKey = (TenantId, String, String);

impl JwtClientCredentialsTokenProvider {
    /// Builds a provider from a `client_id`, a PEM private key, and a signing alg
    /// (`ES384` or `RS384`) that trusts no provider origin beyond the token
    /// endpoint's own and maps no provider to a tenant (so it obtains no
    /// token), with the default [`ClientTimeouts`]. Returns `None` if the key
    /// can't be parsed.
    pub fn new(client_id: &str, private_key_pem: &str, signing_alg: &str) -> Option<Arc<Self>> {
        Self::new_with(
            client_id,
            private_key_pem,
            signing_alg,
            TrustedProviders::default(),
            ProviderTenants::default(),
            ProviderClients::default(),
            ClientTimeouts::default(),
        )
    }

    /// [`Self::new`] with the operator's trusted provider origins, the
    /// providers mapped to each tenant, and the provider locations
    /// restricted to listed clients.
    pub fn new_with_trusted_providers(
        client_id: &str,
        private_key_pem: &str,
        signing_alg: &str,
        trusted_providers: TrustedProviders,
        provider_tenants: ProviderTenants,
        provider_clients: ProviderClients,
    ) -> Option<Arc<Self>> {
        Self::new_with(
            client_id,
            private_key_pem,
            signing_alg,
            trusted_providers,
            provider_tenants,
            provider_clients,
            ClientTimeouts::default(),
        )
    }

    /// [`Self::new`] with explicit bounds on the metadata and token requests.
    pub fn new_with_timeouts(
        client_id: &str,
        private_key_pem: &str,
        signing_alg: &str,
        timeouts: ClientTimeouts,
    ) -> Option<Arc<Self>> {
        Self::new_with(
            client_id,
            private_key_pem,
            signing_alg,
            TrustedProviders::default(),
            ProviderTenants::default(),
            ProviderClients::default(),
            timeouts,
        )
    }

    /// [`Self::new`] with the trusted provider origins, the providers mapped
    /// to each tenant, the provider locations restricted to listed clients,
    /// and the request bounds.
    pub fn new_with(
        client_id: &str,
        private_key_pem: &str,
        signing_alg: &str,
        trusted_providers: TrustedProviders,
        provider_tenants: ProviderTenants,
        provider_clients: ProviderClients,
        timeouts: ClientTimeouts,
    ) -> Option<Arc<Self>> {
        let (alg, key) = match signing_alg {
            "ES384" => (
                Algorithm::ES384,
                EncodingKey::from_ec_pem(private_key_pem.as_bytes()).ok()?,
            ),
            "RS384" => (
                Algorithm::RS384,
                EncodingKey::from_rsa_pem(private_key_pem.as_bytes()).ok()?,
            ),
            _ => return None,
        };
        let kid = derive_public_jwk(private_key_pem, signing_alg)
            .and_then(|jwk| jwk.get("kid").and_then(|v| v.as_str()).map(String::from));
        // `Client::new()` panics the same way when the TLS backend cannot start.
        let client = trusted_providers
            .client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(timeouts.connect)
            .read_timeout(timeouts.read)
            .timeout(timeouts.total)
            .build()
            .expect("bulk-submit OAuth HTTP client configuration is valid");
        Some(Arc::new(Self {
            client,
            client_id: client_id.to_string(),
            signing_alg: alg,
            encoding_key: key,
            kid,
            trusted_providers,
            provider_tenants,
            provider_clients,
            cache: Mutex::new(HashMap::new()),
        }))
    }

    /// Refuses a redirect of the metadata GET to a URL that may not serve
    /// the `oauthMetadataUrl` ([`TrustedProviders::provider_refusal`]: the
    /// hop is where the metadata is read from, so an origin named only as a
    /// destination is refused), or that no location mapped to `tenant`
    /// covers. With a
    /// proxy set and the address rules in force, a hop whose name resolves
    /// to any private address is refused as well, as
    /// [`TrustedProviders::redirect_policy`] does for the clients that
    /// follow redirects themselves.
    async fn require_metadata_hop(
        &self,
        next: &reqwest::Url,
        tenant: &TenantId,
        shown: &str,
    ) -> Result<(), FileTokenError> {
        if let Some(reason) = self.trusted_providers.provider_refusal(next.as_str()) {
            return Err(FileTokenError::Unavailable(format!(
                "metadata GET {shown} was redirected to a URL that {reason}"
            )));
        }
        if let Some(reason) = self.trusted_providers.resolved_refusal(next.as_str()).await {
            return Err(FileTokenError::Unavailable(format!(
                "metadata GET {shown} was redirected to a URL that {reason}"
            )));
        }
        if origin_of(next.as_str()).is_none() {
            return Err(FileTokenError::Unavailable(format!(
                "metadata GET {shown} was redirected to a URL with no origin"
            )));
        }
        self.provider_tenants.require(next.as_str(), tenant)
    }

    /// Resolves the token endpoint from a SMART/OAuth metadata URL, for a
    /// submission of `tenant`. At most [`MAX_REDIRECTS`] redirects are
    /// followed, each only to a URL [`Self::require_metadata_hop`] accepts.
    async fn discover_token_endpoint(
        &self,
        tenant: &TenantId,
        oauth_metadata_url: &str,
    ) -> Result<String, FileTokenError> {
        let shown = redact_url(oauth_metadata_url);
        let unavailable = |reason: String| FileTokenError::Unavailable(reason);
        let mut url = reqwest::Url::parse(oauth_metadata_url)
            .map_err(|_| unavailable(format!("oauthMetadataUrl {shown} is not an absolute URL")))?;
        let mut hops = 0;
        let resp = loop {
            let resp = self
                .client
                .get(url.clone())
                .send()
                .await
                .map_err(|e| unavailable(send_failure("metadata GET", &shown, &e)))?;
            let Some(next) = redirect_target(&resp) else {
                break resp;
            };
            if hops >= MAX_REDIRECTS {
                return Err(unavailable(format!(
                    "metadata GET {shown} was redirected more than {MAX_REDIRECTS} times"
                )));
            }
            hops += 1;
            self.require_metadata_hop(&next, tenant, &shown).await?;
            url = next;
        };
        if !resp.status().is_success() {
            return Err(unavailable(format!(
                "metadata GET {shown} returned HTTP {}",
                resp.status()
            )));
        }
        let meta =
            read_json_body(resp, MAX_METADATA_BYTES, &format!("metadata at {shown}")).await?;
        meta.get("token_endpoint")
            .and_then(|v| v.as_str())
            .map(String::from)
            .ok_or_else(|| unavailable(format!("metadata at {shown} names no token_endpoint")))
    }

    /// Mints + signs a `private_key_jwt` client assertion for `token_endpoint`.
    fn client_assertion(&self, token_endpoint: &str) -> Option<String> {
        let now = chrono::Utc::now().timestamp();
        let claims = serde_json::json!({
            "iss": self.client_id,
            "sub": self.client_id,
            "aud": token_endpoint,
            "exp": now + 300,
            "iat": now,
            "jti": uuid::Uuid::new_v4().to_string(),
        });
        let mut header = Header::new(self.signing_alg);
        header.typ = Some("JWT".to_string());
        header.kid = self.kid.clone();
        jsonwebtoken::encode(&header, &claims, &self.encoding_key).ok()
    }

    async fn request_token(
        &self,
        token_endpoint: &str,
        scope: &str,
    ) -> Result<(String, Instant), FileTokenError> {
        let shown = redact_url(token_endpoint);
        let unavailable = |reason: String| FileTokenError::Unavailable(reason);
        let assertion = self
            .client_assertion(token_endpoint)
            .ok_or_else(|| unavailable("the client assertion could not be signed".to_string()))?;
        let params = [
            ("grant_type", "client_credentials"),
            ("scope", scope),
            (
                "client_assertion_type",
                "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
            ),
            ("client_assertion", &assertion),
        ];
        let resp = self
            .client
            .post(token_endpoint)
            .form(&params)
            .send()
            .await
            .map_err(|e| unavailable(send_failure("token POST", &shown, &e)))?;
        if resp.status().is_redirection() {
            return Err(unavailable(format!(
                "token POST {shown} answered with a redirect (HTTP {}), which is not followed",
                resp.status()
            )));
        }
        if !resp.status().is_success() {
            return Err(unavailable(format!(
                "token POST {shown} returned HTTP {}",
                resp.status()
            )));
        }
        let body = read_json_body(
            resp,
            MAX_TOKEN_RESPONSE_BYTES,
            &format!("token response from {shown}"),
        )
        .await?;
        let token = body
            .get("access_token")
            .and_then(|v| v.as_str())
            .ok_or_else(|| unavailable(format!("token response from {shown} has no access_token")))?
            .to_string();
        let expires_in = body
            .get("expires_in")
            .and_then(|v| v.as_u64())
            .unwrap_or(300);
        // Refresh ~30s before expiry.
        // Refresh ~30s before expiry. `expires_in` is the provider's number:
        // bounded, and added with checked arithmetic, so no value it sends
        // can fault the worker.
        let expiry = Instant::now()
            .checked_add(token_ttl(expires_in))
            .ok_or_else(|| {
                FileTokenError::Unavailable("token expiry is beyond the clock".to_string())
            })?;
        Ok((token, expiry))
    }
}

#[async_trait]
impl FileTokenProvider for JwtClientCredentialsTokenProvider {
    async fn token(
        &self,
        tenant: &TenantId,
        owner: Option<&str>,
        oauth_metadata_urls: &[String],
        scope: &str,
        destination: &str,
    ) -> Result<String, FileTokenError> {
        let metadata_url = oauth_metadata_urls.first().ok_or_else(|| {
            FileTokenError::Unavailable("the submission names no oauthMetadataUrl".to_string())
        })?;
        let metadata_origin = origin_of(metadata_url).ok_or_else(|| {
            FileTokenError::Unavailable(format!(
                "oauthMetadataUrl {} has no origin",
                redact_url(metadata_url)
            ))
        })?;
        self.trusted_providers
            .require_resolved(&metadata_origin)
            .await?;
        self.provider_tenants.require(metadata_url, tenant)?;
        self.provider_clients.require(metadata_url, owner)?;

        let token_endpoint = self.discover_token_endpoint(tenant, metadata_url).await?;
        let token_origin = origin_of(&token_endpoint).ok_or_else(|| {
            FileTokenError::Unavailable(format!(
                "token_endpoint {} has no origin",
                redact_url(&token_endpoint)
            ))
        })?;
        self.trusted_providers
            .require_resolved(&token_origin)
            .await?;
        // The client assertion is presented at the token endpoint, which the
        // metadata names: it must be at a location mapped to the tenant too.
        self.provider_tenants.require(&token_endpoint, tenant)?;
        self.provider_clients.require(&token_endpoint, owner)?;

        let destination_origin = origin_of(destination).ok_or_else(|| {
            FileTokenError::Unavailable(format!(
                "destination {} has no origin",
                redact_url(destination)
            ))
        })?;
        if !self
            .trusted_providers
            .sends_token(&token_origin, &destination_origin)
        {
            return Err(FileTokenError::UntrustedDestination {
                destination: destination_origin,
                token_origin,
            });
        }
        // The token was issued to HFS, not to the tenant: it is attached only
        // to a request at a location mapped to the tenant, whichever provider
        // the authorization server also issues tokens for.
        self.provider_tenants.require(destination, tenant)?;
        self.provider_clients.require(destination, owner)?;

        let cache_key = (tenant.clone(), token_endpoint.clone(), scope.to_string());

        // Serve a cached, unexpired token.
        {
            let cache = self.cache.lock().await;
            if let Some((tok, exp)) = cache.get(&cache_key) {
                if Instant::now() < *exp {
                    return Ok(tok.clone());
                }
            }
        }

        let (token, exp) = self.request_token(&token_endpoint, scope).await?;
        self.cache
            .lock()
            .await
            .insert(cache_key, (token.clone(), exp));
        Ok(token)
    }
}

/// Derives the public JWK (with RFC 7638 thumbprint as `kid`) from a PEM private key.
///
/// Supports **ES384 (P-384) only**; the key may be PKCS#8 or SEC1 PEM. The
/// `kid` is the RFC 7638 thumbprint: the base64url (no padding) SHA-256 of the
/// canonical `{"crv","kty","x","y"}` members.
///
/// Returns `None` in three cases:
///
/// - `RS384`, deliberately: deriving the RSA public key would need the `rsa`
///   crate, which carries RUSTSEC-2023-0071 (#560). An RS384 deployment
///   therefore publishes no key and signs without a `kid`.
/// - Any other algorithm.
/// - A key that cannot be parsed as a P-384 key.
pub(crate) fn derive_public_jwk(pem: &str, alg: &str) -> Option<Value> {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use sha2::{Digest, Sha256};

    match alg {
        "ES384" => {
            use p384::elliptic_curve::sec1::ToSec1Point;
            use p384::pkcs8::DecodePrivateKey;

            let secret = p384::SecretKey::from_pkcs8_pem(pem)
                .or_else(|_| p384::SecretKey::from_sec1_pem(pem))
                .ok()?;
            let point = secret.public_key().to_sec1_point(false);
            let x = URL_SAFE_NO_PAD.encode(point.x()?);
            let y = URL_SAFE_NO_PAD.encode(point.y()?);
            // RFC 7638 §3.3: required EC members in lexicographic order.
            let canonical = format!(r#"{{"crv":"P-384","kty":"EC","x":"{x}","y":"{y}"}}"#);
            let kid = URL_SAFE_NO_PAD.encode(Sha256::digest(canonical.as_bytes()));
            Some(serde_json::json!({
                "kty": "EC",
                "crv": "P-384",
                "x": x,
                "y": y,
                "kid": kid,
                "use": "sig",
                "alg": "ES384",
            }))
        }
        // RS384 derivation is deliberately not offered: the only pure-Rust
        // RSA implementation carries RUSTSEC-2023-0071 (Marvin Attack timing
        // sidechannel) with no fixed release — the same reason jwe.rs rejects
        // RSA-OAEP. An RS384 deployment registers its public key with the
        // recipient out-of-band; the JWKS endpoint serves an empty set, as
        // its handler documents.
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A throwaway EC P-384 (secp384r1) PKCS#8 private key, generated solely for
    // these tests — not used anywhere else.
    const TEST_ES384_PEM: &str = "-----BEGIN PRIVATE KEY-----\n\
MIG2AgEAMBAGByqGSM49AgEGBSuBBAAiBIGeMIGbAgEBBDDL2uAdbDMvTFQ/r+Tz\n\
45fPr+tTiZPaq7mKcF2g1fmOCRMSdkSMLaRBzWbIwOE8GxOhZANiAASjv7NSBHxr\n\
k5K6g75uWMf/NsVu7ay2lO8vuu9EC12UBjDQ+297+9I7+IlSzRmoWKUT0fVrOeoB\n\
gMMPIjEueYREkCGj6cILnLaP5hAey+Q7JjRgVO6Xqf0u2uCO6yn8UTU=\n\
-----END PRIVATE KEY-----\n";

    #[test]
    fn trusted_providers_parse_origins_only() {
        let trusted = TrustedProviders::parse([
            " https://auth.example.org ",
            "https://files.example.org:8443/",
            "",
            "HTTPS://Auth.Example.org",
        ])
        .expect("origins parse");
        assert_eq!(
            trusted,
            TrustedProviders {
                origins: vec![
                    "https://auth.example.org".to_string(),
                    "https://files.example.org:8443".to_string(),
                ],
                providers: vec![
                    "https://auth.example.org".to_string(),
                    "https://files.example.org:8443".to_string(),
                ],
                destinations: Vec::new(),
                private_networks: false,
            }
        );
        assert!(
            !trusted.sends_token("https://auth.example.org", "https://files.example.org:8443"),
            "a bare origin receives no other origin's token"
        );
        assert!(trusted.sends_token("https://auth.example.org", "https://auth.example.org"));
        assert!(trusted.contains("https://auth.example.org"));
        assert!(!trusted.contains("http://auth.example.org"));
        assert!(!trusted.contains("https://auth.example.org:8443"));

        assert!(TrustedProviders::parse(["", "  "]).unwrap().is_empty());
        assert!(
            TrustedProviders::parse(Vec::<String>::new())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn trusted_providers_bind_destinations_to_the_provider_that_issued_the_token() {
        let trusted = TrustedProviders::parse([
            "https://auth.a.example => https://fhir.a.example | https://files.a.example/",
            "https://auth.b.example=>https://files.b.example",
            "https://auth.a.example=>https://archive.a.example",
            "https://auth.c.example",
        ])
        .expect("entries parse");

        for origin in [
            "https://auth.a.example",
            "https://fhir.a.example",
            "https://files.a.example",
            "https://archive.a.example",
            "https://auth.b.example",
            "https://files.b.example",
            "https://auth.c.example",
        ] {
            assert!(trusted.contains(origin), "{origin} is listed");
            assert_eq!(trusted.refusal(&format!("{origin}/m.json")), None);
        }
        assert_eq!(trusted.origins().count(), 7);

        for destination in [
            "https://auth.a.example",
            "https://fhir.a.example",
            "https://files.a.example",
            "https://archive.a.example",
        ] {
            assert!(
                trusted.sends_token("https://auth.a.example", destination),
                "{destination}"
            );
        }
        for (token_origin, destination) in [
            ("https://auth.a.example", "https://files.b.example"),
            ("https://auth.a.example", "https://auth.b.example"),
            ("https://auth.a.example", "https://auth.c.example"),
            ("https://auth.b.example", "https://files.a.example"),
            ("https://auth.c.example", "https://files.a.example"),
            ("https://fhir.a.example", "https://auth.a.example"),
            ("https://files.a.example", "https://fhir.a.example"),
        ] {
            assert!(
                !trusted.sends_token(token_origin, destination),
                "{token_origin} -> {destination}"
            );
        }
        assert!(trusted.sends_token("https://auth.b.example", "https://files.b.example"));

        // Without a list a token still goes only to its own token endpoint.
        let none = TrustedProviders::default();
        assert!(none.sends_token("https://auth.a.example", "https://auth.a.example"));
        assert!(!none.sends_token("https://auth.a.example", "https://files.a.example"));
    }

    #[test]
    fn a_destination_only_origin_is_listed_but_is_not_a_provider() {
        let trusted = TrustedProviders::parse([
            "https://auth.a.example=>https://fhir.a.example|https://files.a.example",
            "https://auth.b.example=>https://files.b.example|https://auth.c.example",
            "https://auth.c.example",
            "https://fhir.a.example=>https://archive.a.example",
        ])
        .expect("entries parse");

        // Bare entries and left sides, in the order first named.
        assert_eq!(
            trusted.providers().collect::<Vec<_>>(),
            [
                "https://auth.a.example",
                "https://auth.b.example",
                "https://auth.c.example",
                "https://fhir.a.example",
            ]
        );
        assert_eq!(trusted.origins().count(), 7);

        for origin in [
            "https://files.a.example",
            "https://files.b.example",
            "https://archive.a.example",
        ] {
            assert!(trusted.contains(origin), "{origin} is fetched from");
            assert!(!trusted.is_provider(origin), "{origin}");
            assert_eq!(trusted.refusal(&format!("{origin}/a.ndjson")), None);
            assert_eq!(
                trusted.provider_refusal(&format!("{origin}/token")),
                Some(DESTINATION_ONLY),
                "{origin}"
            );
            assert_eq!(
                trusted.require(origin),
                Err(FileTokenError::UntrustedProvider {
                    origin: origin.to_string()
                })
            );
        }
        // A destination that is also listed bare, or on the left of another
        // entry, keeps the provider role.
        for origin in ["https://auth.c.example", "https://fhir.a.example"] {
            assert!(trusted.is_provider(origin), "{origin}");
            assert_eq!(trusted.provider_refusal(&format!("{origin}/token")), None);
            assert_eq!(trusted.require(origin), Ok(()));
        }
        assert_eq!(
            trusted.provider_refusal("https://stranger.example/token"),
            Some(NOT_LISTED)
        );

        // Without a list every origin may be a provider.
        let none = TrustedProviders::default();
        assert_eq!(
            none.provider_refusal("https://anything.example/token"),
            None
        );
        assert_eq!(none.providers().count(), 0);
    }

    #[test]
    fn trusted_providers_refuse_malformed_destination_entries() {
        for entry in [
            "https://auth.example.org=>",
            "https://auth.example.org=> | ",
            "=>https://files.example.org",
            "https://auth.example.org=>https://files.example.org/bulk",
            "https://auth.example.org/realms/x=>https://files.example.org",
            "https://auth.example.org=>files.example.org",
            "https://auth.example.org=>https://a.example=>https://b.example",
        ] {
            assert!(TrustedProviders::parse([entry]).is_err(), "{entry}");
        }
    }

    #[test]
    fn trusted_providers_refuse_paths_and_hostless_entries() {
        for entry in [
            "https://auth.example.org/realms/fhir",
            "https://auth.example.org/?x=1",
            "https://auth.example.org/#frag",
            "auth.example.org",
            "data:text/plain,hi",
            "not a url",
        ] {
            let err = TrustedProviders::parse([entry]).expect_err(entry);
            assert!(err.contains(entry), "{err}");
        }
    }

    #[test]
    fn trusted_providers_require_only_when_configured() {
        let none = TrustedProviders::default();
        assert_eq!(none.require("https://anything.example"), Ok(()));

        let some = TrustedProviders::parse(["https://auth.example.org"]).unwrap();
        assert_eq!(some.require("https://auth.example.org"), Ok(()));
        assert_eq!(
            some.require("https://other.example.org"),
            Err(FileTokenError::UntrustedProvider {
                origin: "https://other.example.org".to_string()
            })
        );
    }

    #[test]
    fn without_a_list_private_addresses_are_refused_unless_allowed() {
        let guarded = TrustedProviders::default();
        for url in [
            "http://127.0.0.1:9/internal-probe",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/x",
            "https://10.0.0.5/.well-known/smart-configuration",
        ] {
            assert_eq!(
                guarded.refusal(url),
                Some(crate::bulk_submit_egress::REFUSED_DESTINATION),
                "{url}"
            );
        }
        assert_eq!(guarded.refusal("https://provider.example.org/m.json"), None);
        assert!(matches!(
            guarded.require("http://169.254.169.254"),
            Err(FileTokenError::Unavailable(reason)) if reason.contains("is not a permitted destination")
        ));

        let allowed = TrustedProviders::default().allowing_private_networks(true);
        assert_eq!(allowed.refusal("http://127.0.0.1:9/internal-probe"), None);
        assert_eq!(allowed.require("http://169.254.169.254"), Ok(()));

        // A listed private origin is the operator's choice; an unlisted one is
        // refused as unlisted, with or without the switch.
        for listed in [
            TrustedProviders::parse(["http://10.0.0.5:8080"]).unwrap(),
            TrustedProviders::parse(["http://10.0.0.5:8080"])
                .unwrap()
                .allowing_private_networks(true),
        ] {
            assert_eq!(listed.refusal("http://10.0.0.5:8080/m.json"), None);
            assert_eq!(
                listed.refusal("http://10.0.0.6:8080/m.json"),
                Some(NOT_LISTED)
            );
        }
    }

    #[tokio::test]
    async fn through_a_proxy_a_name_that_resolves_inward_is_refused_before_the_request() {
        let guarded = TrustedProviders::default();
        let inward = "http://localhost:9/manifest.json";
        assert_eq!(
            guarded.resolved_refusal_when(true, inward).await,
            Some(crate::bulk_submit_egress::REFUSED_DESTINATION)
        );
        // Without a proxy the client's resolver is what refuses the name.
        assert_eq!(guarded.resolved_refusal_when(false, inward).await, None);
        // A name this host cannot resolve is left to the proxy, and a literal
        // address is judged by `refusal`.
        for url in [
            "http://provider.invalid/manifest.json",
            "http://127.0.0.1:9/manifest.json",
            "not a url",
        ] {
            assert_eq!(
                guarded.resolved_refusal_when(true, url).await,
                None,
                "{url}"
            );
        }

        // The address rules are off: nothing is resolved.
        for unguarded in [
            TrustedProviders::default().allowing_private_networks(true),
            TrustedProviders::parse(["http://localhost:9"]).unwrap(),
        ] {
            assert_eq!(unguarded.resolved_refusal_when(true, inward).await, None);
        }
    }

    /// The redirecting server is on loopback only because the test server
    /// is: the policy judges the hop, not the first request.
    #[tokio::test]
    async fn through_a_proxy_a_redirect_to_a_name_that_resolves_inward_is_not_followed() {
        let target = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(200))
            .mount(&target)
            .await;
        let origin = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(302).insert_header(
                "Location",
                format!("http://localhost:{}/secret.ndjson", target.address().port()),
            ))
            .mount(&origin)
            .await;
        let client = |proxied: bool| {
            reqwest::Client::builder()
                .redirect(TrustedProviders::default().redirect_policy_when(proxied, false))
                .no_proxy()
                .build()
                .unwrap()
        };

        let error = client(true)
            .get(format!("{}/file.ndjson", origin.uri()))
            .send()
            .await
            .expect_err("the hop is refused");
        assert!(error.is_redirect(), "{error:?}");
        assert!(
            format!("{error:?}").contains("is not a permitted destination"),
            "{error:?}"
        );
        assert!(target.received_requests().await.unwrap().is_empty());

        // Without a proxy the policy leaves the name to the client's
        // resolver, which this plain client does not have.
        let response = client(false)
            .get(format!("{}/file.ndjson", origin.uri()))
            .send()
            .await
            .expect("the hop is followed");
        assert!(response.status().is_success());
        assert_eq!(target.received_requests().await.unwrap().len(), 1);
    }

    fn loopback_provider() -> Arc<JwtClientCredentialsTokenProvider> {
        JwtClientCredentialsTokenProvider::new_with(
            "cid",
            TEST_ES384_PEM,
            "ES384",
            TrustedProviders::default().allowing_private_networks(true),
            ProviderTenants::default(),
            ProviderClients::default(),
            ClientTimeouts::default(),
        )
        .unwrap()
    }

    fn unavailable<T: std::fmt::Debug>(result: Result<T, FileTokenError>) -> String {
        match result {
            Err(FileTokenError::Unavailable(reason)) => reason,
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    const STREAMED_BODY_BYTES: usize = 32 * 1024 * 1024;

    #[tokio::test]
    async fn metadata_declared_above_the_limit_is_not_read() {
        use crate::response_body::test_support::padded;

        let limit = MAX_METADATA_BYTES as usize;
        let metadata = serde_json::json!({"token_endpoint": "https://auth.example.org/token"});
        let provider = loopback_provider();
        for (length, accepted) in [(limit, true), (limit + 1, false)] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::any())
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_raw(padded(&metadata, length), "application/json"),
                )
                .mount(&server)
                .await;
            let url = format!("{}/.well-known/smart-configuration", server.uri());

            let result = provider
                .discover_token_endpoint(&TenantId::new("t"), &url)
                .await;

            if accepted {
                assert_eq!(result.as_deref(), Ok("https://auth.example.org/token"));
            } else {
                let reason = unavailable(result);
                assert!(
                    reason.contains(&format!("larger than the {limit}-byte limit")),
                    "{reason}"
                );
            }
        }
    }

    #[tokio::test]
    async fn streamed_metadata_is_dropped_once_it_passes_the_limit() {
        use crate::response_body::test_support::chunked_body_server;

        let (uri, served) = chunked_body_server("200 OK", STREAMED_BODY_BYTES).await;

        let reason = unavailable(
            loopback_provider()
                .discover_token_endpoint(&TenantId::new("t"), &format!("{uri}/metadata"))
                .await,
        );

        assert!(
            reason.contains(&format!("larger than the {MAX_METADATA_BYTES}-byte limit")),
            "{reason}"
        );
        let sent = served.await.unwrap();
        assert!(sent < STREAMED_BODY_BYTES, "the whole body was read");
    }

    #[tokio::test]
    async fn token_response_declared_above_the_limit_is_not_read() {
        use crate::response_body::test_support::padded;

        let limit = MAX_TOKEN_RESPONSE_BYTES as usize;
        let tokens = serde_json::json!({"access_token": "tok-abc", "expires_in": 300});
        let provider = loopback_provider();
        for (length, accepted) in [(limit, true), (limit + 1, false)] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::any())
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_raw(padded(&tokens, length), "application/json"),
                )
                .mount(&server)
                .await;
            let url = format!("{}/token", server.uri());

            let result = provider.request_token(&url, "system/*.rs").await;

            if accepted {
                assert_eq!(result.unwrap().0, "tok-abc");
            } else {
                let reason = unavailable(result);
                assert!(
                    reason.contains(&format!("larger than the {limit}-byte limit")),
                    "{reason}"
                );
            }
        }
    }

    #[tokio::test]
    async fn streamed_token_response_is_dropped_once_it_passes_the_limit() {
        use crate::response_body::test_support::chunked_body_server;

        let (uri, served) = chunked_body_server("200 OK", STREAMED_BODY_BYTES).await;

        let reason = unavailable(
            loopback_provider()
                .request_token(&format!("{uri}/token"), "system/*.rs")
                .await,
        );

        assert!(
            reason.contains(&format!(
                "larger than the {MAX_TOKEN_RESPONSE_BYTES}-byte limit"
            )),
            "{reason}"
        );
        let sent = served.await.unwrap();
        assert!(sent < STREAMED_BODY_BYTES, "the whole body was read");
    }

    #[tokio::test]
    async fn without_a_list_the_oauth_client_does_not_reach_a_private_address() {
        let server = wiremock::MockServer::start().await;
        // Both origins are mapped to the tenant, so what refuses them is the
        // address rule and not the missing mapping.
        let provider = JwtClientCredentialsTokenProvider::new_with(
            "cid",
            TEST_ES384_PEM,
            "ES384",
            TrustedProviders::default(),
            ProviderTenants::parse([
                format!("{}=t", server.uri()),
                format!("http://localhost:{}=t", server.address().port()),
                format!("http://no-such-host.invalid:{}=t", server.address().port()),
            ])
            .unwrap(),
            ProviderClients::default(),
            ClientTimeouts::default(),
        )
        .unwrap();
        async fn reason_for(
            provider: &JwtClientCredentialsTokenProvider,
            metadata: String,
        ) -> String {
            let err = provider
                .token(
                    &TenantId::new("t"),
                    None,
                    std::slice::from_ref(&metadata),
                    "system/*.rs",
                    "https://files.example.org/a.ndjson",
                )
                .await
                .expect_err("no private address is reached");
            match err {
                FileTokenError::Unavailable(reason) => reason,
                other => panic!("{metadata}: {other}"),
            }
        }

        // The submitter wrote the address, so the refusal says why.
        let literal = reason_for(
            &provider,
            format!("{}/.well-known/smart-configuration", server.uri()),
        )
        .await;
        assert!(literal.contains("not a permitted destination"), "{literal}");

        // A name that resolves inward reads like a name that does not resolve.
        let port = server.address().port();
        let inward = reason_for(
            &provider,
            format!("http://localhost:{port}/.well-known/smart-configuration"),
        )
        .await;
        let unresolvable = reason_for(
            &provider,
            format!("http://no-such-host.invalid:{port}/.well-known/smart-configuration"),
        )
        .await;
        assert!(!inward.contains("permitted destination"), "{inward}");
        assert!(inward.starts_with("metadata GET "), "{inward}");
        assert_eq!(
            inward.replace("localhost", "HOST"),
            unresolvable.replace("no-such-host.invalid", "HOST")
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn origin_of_reduces_a_url_to_scheme_host_port() {
        assert_eq!(
            origin_of("https://Files.Example.org/bulk/a.ndjson?sig=1#x").as_deref(),
            Some("https://files.example.org")
        );
        assert_eq!(
            origin_of("http://127.0.0.1:8080/token").as_deref(),
            Some("http://127.0.0.1:8080")
        );
        assert_eq!(
            origin_of("https://a.example:443/x").as_deref(),
            Some("https://a.example"),
            "the default port is dropped"
        );
        assert_eq!(origin_of("data:text/plain,hi"), None);
        assert_eq!(origin_of("/relative"), None);
    }

    #[test]
    fn token_ttl_keeps_the_refresh_margin_within_bounds() {
        assert_eq!(token_ttl(300), Duration::from_secs(270));
        assert_eq!(token_ttl(31), Duration::from_secs(1));
        assert_eq!(token_ttl(30), Duration::from_secs(1));
        assert_eq!(token_ttl(0), Duration::from_secs(1));
        assert_eq!(token_ttl(7 * 24 * 60 * 60), MAX_TOKEN_TTL);
        assert_eq!(token_ttl(u64::MAX), MAX_TOKEN_TTL);
        // What the overflow was: adding the bounded value never panics.
        let _ = Instant::now() + token_ttl(u64::MAX);
    }

    #[test]
    fn test_new_rejects_unsupported_alg() {
        assert!(JwtClientCredentialsTokenProvider::new("cid", TEST_ES384_PEM, "HS256").is_none());
    }

    #[test]
    fn test_new_rejects_malformed_es384_key() {
        assert!(JwtClientCredentialsTokenProvider::new("cid", "not-a-pem", "ES384").is_none());
    }

    #[test]
    fn test_new_rejects_malformed_rs384_key() {
        assert!(JwtClientCredentialsTokenProvider::new("cid", "not-a-pem", "RS384").is_none());
    }

    #[test]
    fn test_new_accepts_es384_key_and_mints_assertion() {
        let provider = JwtClientCredentialsTokenProvider::new("my-client", TEST_ES384_PEM, "ES384")
            .expect("valid ES384 key");
        assert_eq!(provider.signing_alg, Algorithm::ES384);

        // The signed client assertion is a well-formed 3-segment compact JWS.
        let assertion = provider
            .client_assertion("https://idp.example.com/token")
            .expect("assertion minted");
        assert_eq!(assertion.split('.').count(), 3);
    }

    // ---- derive_public_jwk / client-assertion `kid` (#529) -----------------

    // The public point and RFC 7638 thumbprint of `TEST_ES384_PEM`, computed
    // independently of this crate: `openssl ec -text` for the public point,
    // then Python's `hashlib.sha256` over
    // `{"crv":"P-384","kty":"EC","x":"<x>","y":"<y>"}`, base64url, no padding.
    const TEST_ES384_X: &str = "o7-zUgR8a5OSuoO-bljH_zbFbu2stpTvL7rvRAtdlAYw0Ptve_vSO_iJUs0ZqFil";
    const TEST_ES384_Y: &str = "E9H1aznqAYDDDyIxLnmERJAho-nCC5y2j-YQHsvkOyY0YFTul6n9Ltrgjusp_FE1";
    const TEST_ES384_KID: &str = "RIm6zOzFR3cMAG9PzzAubmfag2C2EKZa4w_Xnb_fuQM";

    // An RSA-2048 PKCS#8 key generated for the Bulk Import UI tests
    // (`crates/ui/tests/bulk_import_http.rs`, `TEST_RSA_KEY`) and copied here
    // verbatim; it protects nothing.
    const TEST_RSA_PEM: &str = "-----BEGIN PRIVATE KEY-----
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDH1Fo0WDU06NHP
2JGiQSqMn40gjDALiqnTgxBFi/9i+Th4cTKXCYMmcpzQKCyWIhgtNF8no672XQsD
O3zixg7YdGNJPdaO90lJmY8k7jm/jfGqzgnEYunmD1W1RY0OqkUo+Ni/4FVo/6uJ
lZFrP7lTE5ZsY90CZc1/isVbYWgwZnhcOCNQfm5EkeMgNPShizoJJpEgGadnVlP1
9sWEckO1lEY5Ed5fl6Rhb1EO+c7cCSug4WRATWSEP5pUhoulN6JUyxy7BAe9YZ5d
Lx7Du6SBDmG8K8lOzqvAA1vVqcA85JYBZeMd+sTYCmTsW//bnBAymZRKMcbosyjk
UdDZxR7VAgMBAAECggEAAPBerSqLwBHk5eSflh9zJ/1niYZTszqABi2/p6p/Xqpl
yxg79garxc0wTYAHQsC9RNt7yKQTj0aSRNWFMtzGHOK78rdXfYBnPpXczZePnw1u
j/Dv8LZpCtNwDksptJfWC6IcYD1IPl4ye5HZHe1CJuooCIJ3nYCOV3zhM31pszjo
b4r+cm6SDxFnuAYtH6ngvvsN+pGht/DyN6u1KY5d06JNQ0aDCuGsRayZ55jHJubU
1VRvqeBmcn4xkiWkvcfQuE72rbojoTCtupOaVmLjiOxd7F1IvNKKbbJIBbMlc7VX
dnzMTLF2MCCYYtRzZUIlbZ7qSVSSOh89SUA8aNg0iQKBgQD7PFUU910UfQ77wIEr
gOl062yskJMT97hfBl6HGTGfpmnHqS8L7ZZmTybNGznS4rZuiPC/uUEGMr01tnRD
GlVBpugfe/8AO6J2nUY9e1IBplvhwB7uuy8MpwmkL1CzbDcat+s5f7GDvlLK6u18
XKKtnK8GVaHzXXjSjyaFrE6iHwKBgQDLnnWw7SqW4+0BaenhWC51iHd2GeIQJQ0s
cXFs5N6+i87UVaqSErAdFMRt08ocieO5t2v03YT2hiYSFxxgdpGDEG18e4/T/sQW
T18fqo9iFaFmZ2Hzk3uRI2HG4FfYetwyv97nVEH0EibrKd/dSnZ8JbB87VR0LfhO
c4srqPnoiwKBgF3Db5GKnE+IOO5WMx8UVozPTFi/AFVEb6fvTZooGfAWgIYGq0tN
WYNHaRjFX3hIKoPoUcmMDyuMBjekp5Ffo5AEBb+yXEIu/3w7SDqr6rg46TPAqwq4
C2AyexOuoPTFn282UvC7qnmbr3SR5x4xyHj48A1yKiYUrYIP8PWUkChLAoGAWHkV
sjaa1s1aYc7fbKagKTmOjqZYb6NpwfHY0vPvROQCjohagPXVyA0J/J6VpyjS5hMo
uVC3QVawnBOmpNNgDo7Iw9n8eKSuFvON5Xh6rKexZYluKiPfAQVaqss34DwiCXsN
I36c2aw5dNzRBJoiOXc25FFK7OA8j/nscqANVlkCgYEAhgRQc/atd/GYETp2a8sn
8nYahjwwC4lU753b9/akn3GQcE9T65yRoeqFi63v7AAwxwIUFZnxv4CuI/sgSYEL
t+xX6yYqCQTVR3Y9XZgUWohxnpky0zdqat1BAJDzgRCWnZ75B++gDcLgbTYeqaVI
CbOPbIKiVSNWN6XfYk/ZDEU=
-----END PRIVATE KEY-----";

    /// A second P-384 key, distinct from `TEST_ES384_PEM`, built in the test
    /// from a fixed scalar so no key file or RNG is needed.
    fn other_p384_pem() -> String {
        use p384::pkcs8::EncodePrivateKey;
        p384::SecretKey::from_slice(&[0x22; 48])
            .expect("scalar below the P-384 group order")
            .to_pkcs8_pem(Default::default())
            .expect("encode PKCS#8")
            .to_string()
    }

    /// A P-256 key, for the "ES384 asked for, wrong curve supplied" case.
    fn p256_pem() -> String {
        use p256::pkcs8::EncodePrivateKey;
        p256::SecretKey::from_slice(&[0x11; 32])
            .expect("scalar below the P-256 group order")
            .to_pkcs8_pem(Default::default())
            .expect("encode PKCS#8")
            .to_string()
    }

    fn b64url_decode(s: &str) -> Vec<u8> {
        use base64::Engine as _;
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(s)
            .expect("base64url without padding")
    }

    fn jwk_str<'a>(jwk: &'a Value, member: &str) -> &'a str {
        jwk[member]
            .as_str()
            .unwrap_or_else(|| panic!("JWK member `{member}` is a string: {jwk}"))
    }

    /// RFC 7638 §3: SHA-256 over the JWK's required members only, in
    /// lexicographic order with no whitespace, base64url without padding.
    /// For an EC key the required members are `crv`, `kty`, `x` and `y`
    /// (§3.2). A `BTreeMap` serialises sorted and compact, so the canonical
    /// form is built differently from the production `format!`.
    fn rfc7638_thumbprint(jwk: &Value) -> String {
        use base64::Engine as _;
        use sha2::{Digest, Sha256};
        let required: std::collections::BTreeMap<&str, &str> = ["crv", "kty", "x", "y"]
            .into_iter()
            .map(|m| (m, jwk_str(jwk, m)))
            .collect();
        let canonical = serde_json::to_string(&required).expect("serialise");
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(canonical))
    }

    #[test]
    fn derive_public_jwk_publishes_the_es384_public_key() {
        let jwk = derive_public_jwk(TEST_ES384_PEM, "ES384").expect("ES384 key derives");

        assert_eq!(jwk["kty"], "EC");
        assert_eq!(jwk["crv"], "P-384");
        assert_eq!(jwk["use"], "sig");
        assert_eq!(jwk["alg"], "ES384");
        assert_eq!(b64url_decode(jwk_str(&jwk, "x")).len(), 48);
        assert_eq!(b64url_decode(jwk_str(&jwk, "y")).len(), 48);
        assert!(!jwk_str(&jwk, "kid").is_empty());

        // The public point is the one OpenSSL reports for the same key.
        assert_eq!(jwk["x"], TEST_ES384_X);
        assert_eq!(jwk["y"], TEST_ES384_Y);

        // Exactly the public members: nothing of the private scalar leaks.
        let mut members: Vec<&str> = jwk
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        members.sort_unstable();
        assert_eq!(members, ["alg", "crv", "kid", "kty", "use", "x", "y"]);
    }

    #[test]
    fn derive_public_jwk_kid_is_the_rfc7638_thumbprint() {
        let jwk = derive_public_jwk(TEST_ES384_PEM, "ES384").expect("ES384 key derives");

        // Recomputed from the JWK's own required members...
        assert_eq!(jwk_str(&jwk, "kid"), rfc7638_thumbprint(&jwk));
        // ...and pinned against a value computed outside this crate, so a
        // change that re-keys every registered `kid` cannot pass silently.
        assert_eq!(jwk["kid"], TEST_ES384_KID);
    }

    #[test]
    fn derive_public_jwk_is_stable_and_distinct_per_key() {
        let first = derive_public_jwk(TEST_ES384_PEM, "ES384").unwrap();
        let again = derive_public_jwk(TEST_ES384_PEM, "ES384").unwrap();
        assert_eq!(first, again, "same PEM, same JWK");

        let other_pem = other_p384_pem();
        let other = derive_public_jwk(&other_pem, "ES384").expect("second key derives");
        assert_ne!(first["kid"], other["kid"], "different keys, different kid");
        assert_ne!(first["x"], other["x"]);
        assert_eq!(other["kid"], rfc7638_thumbprint(&other).as_str());
    }

    #[test]
    fn derive_public_jwk_reads_pkcs8_and_sec1_pem_alike() {
        let pkcs8 = other_p384_pem();
        let sec1 = p384::SecretKey::from_slice(&[0x22; 48])
            .unwrap()
            .to_sec1_pem(Default::default())
            .expect("encode SEC1")
            .to_string();
        assert!(sec1.contains("BEGIN EC PRIVATE KEY"));
        assert_eq!(
            derive_public_jwk(&pkcs8, "ES384").expect("PKCS#8"),
            derive_public_jwk(&sec1, "ES384").expect("SEC1"),
        );
    }

    /// The documented RS384 limit, pinned: HFS publishes no key for an RS384
    /// deployment, even with a valid RSA key configured. RSA derivation was
    /// removed because the only pure-Rust RSA implementation carries
    /// RUSTSEC-2023-0071 (Marvin Attack timing sidechannel) with no fixed
    /// release (#560). If RS384 derivation is ever added, this test should
    /// change with it — deliberately, not by accident.
    #[test]
    fn derive_public_jwk_publishes_nothing_for_rs384_by_design() {
        assert!(derive_public_jwk(TEST_RSA_PEM, "RS384").is_none());
        // The algorithm decides, not the key: an EC key labelled RS384 is
        // not published either.
        assert!(derive_public_jwk(TEST_ES384_PEM, "RS384").is_none());
    }

    #[test]
    fn derive_public_jwk_rejects_bad_input_without_panicking() {
        // Not a PEM at all, empty, and a PEM that stops short.
        assert!(derive_public_jwk("not-a-pem", "ES384").is_none());
        assert!(derive_public_jwk("", "ES384").is_none());
        let truncated = &TEST_ES384_PEM[..TEST_ES384_PEM.len() / 2];
        assert!(derive_public_jwk(truncated, "ES384").is_none());

        // ES384 asked for, but the key is on another curve or another family.
        assert!(derive_public_jwk(&p256_pem(), "ES384").is_none());
        assert!(derive_public_jwk(TEST_RSA_PEM, "ES384").is_none());

        // An algorithm the signer does not offer.
        assert!(derive_public_jwk(TEST_ES384_PEM, "HS256").is_none());
        assert!(derive_public_jwk(TEST_ES384_PEM, "").is_none());
    }

    /// A signature a recipient must be able to check: sign through the
    /// production path, then verify with a key built from nothing but the
    /// published JWK.
    #[test]
    fn client_assertion_verifies_against_the_published_jwk() {
        use jsonwebtoken::{DecodingKey, Validation, jwk::Jwk};

        let endpoint = "https://idp.example.com/token";
        let provider = JwtClientCredentialsTokenProvider::new("my-client", TEST_ES384_PEM, "ES384")
            .expect("valid ES384 key");
        let assertion = provider
            .client_assertion(endpoint)
            .expect("assertion minted");

        // What the JWKS endpoint serves, parsed by a standard JWK parser.
        let published = derive_public_jwk(TEST_ES384_PEM, "ES384").unwrap();
        let jwk: Jwk = serde_json::from_value(published.clone()).expect("a well-formed JWK");
        let key = DecodingKey::from_jwk(&jwk).expect("decoding key from the JWK alone");

        let mut validation = Validation::new(Algorithm::ES384);
        validation.set_audience(&[endpoint]);
        let verified = jsonwebtoken::decode::<Value>(&assertion, &key, &validation)
            .expect("the assertion verifies against the published key");

        assert_eq!(verified.header.alg, Algorithm::ES384);
        assert_eq!(verified.header.typ.as_deref(), Some("JWT"));
        assert_eq!(
            verified.header.kid.as_deref(),
            Some(jwk_str(&published, "kid")),
            "header kid names the published key"
        );
        assert_eq!(verified.claims["iss"], "my-client");
        assert_eq!(verified.claims["sub"], "my-client");
        assert_eq!(verified.claims["aud"], endpoint);
    }

    #[test]
    fn client_assertion_does_not_verify_against_another_keys_jwk() {
        use jsonwebtoken::{DecodingKey, Validation, errors::ErrorKind, jwk::Jwk};

        let endpoint = "https://idp.example.com/token";
        let provider = JwtClientCredentialsTokenProvider::new("my-client", TEST_ES384_PEM, "ES384")
            .expect("valid ES384 key");
        let assertion = provider
            .client_assertion(endpoint)
            .expect("assertion minted");

        let other_pem = other_p384_pem();
        let other = derive_public_jwk(&other_pem, "ES384").unwrap();
        let jwk: Jwk = serde_json::from_value(other.clone()).unwrap();
        let key = DecodingKey::from_jwk(&jwk).unwrap();

        let mut validation = Validation::new(Algorithm::ES384);
        validation.set_audience(&[endpoint]);
        let err = jsonwebtoken::decode::<Value>(&assertion, &key, &validation)
            .expect_err("another key's JWK must not verify the assertion");
        assert_eq!(*err.kind(), ErrorKind::InvalidSignature);

        // And the header's kid does not point at that other key either.
        let header = jsonwebtoken::decode_header(&assertion).unwrap();
        assert_ne!(header.kid.as_deref(), Some(jwk_str(&other, "kid")));
    }

    /// The documented RS384 limit on the signing side: no key is derivable, so
    /// the assertion header carries no `kid`. The recipient has to be given
    /// the public key out of band (#529, #560).
    #[test]
    fn rs384_client_assertion_carries_no_kid_by_design() {
        let provider = JwtClientCredentialsTokenProvider::new("my-client", TEST_RSA_PEM, "RS384")
            .expect("valid RS384 key");
        assert!(provider.kid.is_none());

        let assertion = provider
            .client_assertion("https://idp.example.com/token")
            .expect("assertion minted");
        let header = jsonwebtoken::decode_header(&assertion).unwrap();
        assert_eq!(header.alg, Algorithm::RS384);
        assert_eq!(header.typ.as_deref(), Some("JWT"));
        assert_eq!(header.kid, None);
    }

    // ---- provider locations (HFS_BULK_SUBMIT_PROVIDER_TENANTS) -------------

    #[test]
    fn provider_tenants_bind_an_origin_to_the_listed_tenants_only() {
        let bound =
            ProviderTenants::parse(["https://auth.example=tx|ty", "https://data.example=ty"])
                .unwrap();
        assert!(bound.permits("https://auth.example/token", "tx"));
        assert!(bound.permits("https://auth.example", "ty"));
        assert!(bound.permits("https://data.example/bulk/manifest.json?sig=1", "ty"));
        assert!(
            !bound.permits("https://data.example/bulk/manifest.json", "tx"),
            "sharing the authorization server does not share the data origin"
        );
        assert!(!bound.permits("https://auth.example:8443/token", "tx"));
        assert!(!bound.permits("http://auth.example/token", "tx"));
        assert!(!bound.permits("not a url", "tx"));
        assert!(!bound.permits("data:text/plain,hi", "tx"));
    }

    #[test]
    fn provider_tenants_bind_a_path_prefix_by_whole_segments() {
        let bound = ProviderTenants::parse([
            "https://ehr.example/org-a/=tx",
            "https://ehr.example/org-b=ty",
            "https://ehr.example/oauth=tx|ty",
        ])
        .unwrap();
        assert!(bound.permits("https://ehr.example/org-a", "tx"));
        assert!(bound.permits("https://ehr.example/org-a/", "tx"));
        assert!(bound.permits("https://ehr.example/org-a/bulk/Patient.ndjson?x=1", "tx"));
        assert!(bound.permits("https://ehr.example/oauth/token", "tx"));
        assert!(bound.permits("https://ehr.example/oauth/token", "ty"));

        for url in [
            "https://ehr.example/org-b/bulk/Patient.ndjson",
            "https://ehr.example/org-a-2/manifest.json",
            "https://ehr.example/org-a/../org-b/manifest.json",
            "https://ehr.example/org-a/%2e%2e/org-b/manifest.json",
            "https://ehr.example/org-a/..%2Forg-b/manifest.json",
            "https://ehr.example/org-a/..%5corg-b/manifest.json",
            "https://ehr.example/ORG-A/manifest.json",
            "https://ehr.example/",
            "https://ehr.example",
            "https://other.example/org-a/manifest.json",
        ] {
            assert!(!bound.permits(url, "tx"), "{url}");
        }
        assert!(bound.permits("https://ehr.example/org-b/bulk/Patient.ndjson", "ty"));
    }

    #[test]
    fn provider_tenants_refuse_path_parameters_and_encoded_percents_below_a_prefix() {
        let bound = ProviderTenants::parse(["https://ehr.example/org-a=tx"]).unwrap();
        for url in [
            "https://ehr.example/org-a/..;/org-b/manifest.json",
            "https://ehr.example/org-a/..;x=y/org-b/manifest.json",
            "https://ehr.example/org-a/%2e%2e;/org-b/manifest.json",
            "https://ehr.example/org-a/%2E%2e;x=y/org-b/manifest.json",
            "https://ehr.example/org-a/bulk;v=1/manifest.json",
            "https://ehr.example/org-a/manifest.json;jsessionid=abc",
            "https://ehr.example/org-a;x=y/manifest.json",
            "https://ehr.example/org-a/%252e%252e%252forg-b/manifest.json",
            "https://ehr.example/org-a/%252E%252e%252Forg-b/manifest.json",
            "https://ehr.example/org-a/%252e%252e/org-b/manifest.json",
            "https://ehr.example/org-a/..%252forg-b/manifest.json",
            "https://ehr.example/org-a/..%252Forg-b/manifest.json",
            "https://ehr.example/org-a/..%255corg-b/manifest.json",
            "https://ehr.example/org-a/100%25/manifest.json",
            "https://ehr.example/org-a/%25",
        ] {
            assert!(!bound.permits(url, "tx"), "{url}");
            assert!(bound.refusal(url, "tx").is_some(), "{url}");
        }

        for url in [
            "https://ehr.example/org-a",
            "https://ehr.example/org-a/bulk/Patient.ndjson",
            "https://ehr.example/org-a/my%20file.ndjson",
            "https://ehr.example/org-a/caf%C3%A9/Patient.ndjson",
            "https://ehr.example/org-a/a%3Ab/Patient.ndjson",
            "https://ehr.example/org-a/manifest.json?a=1;b=2",
            "https://ehr.example/org-a/manifest.json?next=%252Fx&pct=100%25",
            "https://ehr.example/org-a/manifest.json#a;b%25",
        ] {
            assert!(bound.permits(url, "tx"), "{url}");
        }
    }

    #[test]
    fn provider_tenants_origin_only_entries_cover_path_parameters_and_encoded_percents() {
        let bound = ProviderTenants::parse(["https://ehr.example=tx"]).unwrap();
        for url in [
            "https://ehr.example/bulk/manifest.json;jsessionid=abc",
            "https://ehr.example/org-a/..;/org-b/manifest.json",
            "https://ehr.example/org-a/%252e%252e%252forg-b/manifest.json",
            "https://ehr.example/100%25/manifest.json",
        ] {
            assert!(bound.permits(url, "tx"), "{url}");
        }
    }

    #[test]
    fn provider_tenants_merge_entries_for_one_location() {
        let bound = ProviderTenants::parse([
            "https://ehr.example/org-a=tx",
            "https://ehr.example/org-a/=ty",
            "https://EHR.example:443/org-a=tx",
        ])
        .unwrap();
        assert_eq!(bound.bindings.len(), 1);
        assert!(bound.permits("https://ehr.example/org-a/m.json", "tx"));
        assert!(bound.permits("https://ehr.example/org-a/m.json", "ty"));
    }

    #[test]
    fn provider_tenants_refuse_malformed_locations() {
        for (entry, reason) in [
            ("https://p.example", "is not origin=tenant1|tenant2"),
            ("https://p.example=", "names no tenant"),
            ("https://p.example=|", "names no tenant"),
            ("https://p.example/fhir?a=t1", "has a query or fragment"),
            ("https://p.example/fhir#frag=t1", "has a query or fragment"),
            ("https://p.example/a%2Fb=t1", "percent-encoded slash"),
            ("https://p.example/a;v=1=t1", "has a ';'"),
            (
                "https://p.example/a%252fb=t1",
                "percent-encoded percent sign",
            ),
            ("p.example=t1", "is not an absolute URL"),
            ("data:text/plain,hi=t1", "has no host"),
        ] {
            let err = ProviderTenants::parse([entry]).expect_err(entry);
            assert!(err.contains(reason), "{entry}: {err}");
        }
        assert!(ProviderTenants::parse(["", "  "]).unwrap().is_empty());
    }

    #[test]
    fn provider_tenants_refusal_names_the_origin_and_never_the_query() {
        let bound = ProviderTenants::parse(["https://ehr.example/org-a=tx"]).unwrap();
        assert_eq!(
            bound.refusal("https://ehr.example/org-a/m.json?sig=secret123", "tx"),
            None
        );
        let reason = bound
            .refusal("https://ehr.example/org-b/m.json?sig=secret123", "tx")
            .expect("another provider's path is refused");
        assert!(reason.contains("https://ehr.example"), "{reason}");
        assert!(reason.contains("'tx'"), "{reason}");
        assert!(
            reason.contains("HFS_BULK_SUBMIT_PROVIDER_TENANTS"),
            "{reason}"
        );
        assert!(!reason.contains("secret123"), "{reason}");
        assert_eq!(
            bound.refusal("data:text/plain,hi", "tx").as_deref(),
            Some("has no origin")
        );
    }

    #[test]
    fn provider_tenants_require_reports_the_origin_of_the_refused_url() {
        let bound = ProviderTenants::parse(["https://ehr.example/org-a=tx"]).unwrap();
        let tenant = TenantId::new("tx");
        assert_eq!(
            bound.require("https://ehr.example/org-a/m.json", &tenant),
            Ok(())
        );
        assert_eq!(
            bound.require("https://ehr.example/org-b/m.json?sig=1", &tenant),
            Err(FileTokenError::UnboundProvider {
                origin: "https://ehr.example".to_string(),
                tenant: "tx".to_string(),
            })
        );
    }

    // ---- client-restricted locations (HFS_BULK_SUBMIT_PROVIDER_CLIENTS) ----

    #[test]
    fn provider_clients_admit_only_the_listed_clients_at_a_restricted_location() {
        let clients =
            ProviderClients::parse(["https://ehr.example/org-a=client-a|client-b"]).unwrap();
        assert!(!clients.is_empty());
        let url = "https://ehr.example/org-a/bulk/manifest.json?sig=1";
        assert!(clients.permits(url, Some("client-a")));
        assert!(clients.permits(url, Some("client-b")));
        assert!(!clients.permits(url, Some("client-c")));
        assert!(!clients.permits(url, Some("Client-A")));
        assert!(
            !clients.permits(url, None),
            "no authenticated client matches a restricted location"
        );
        for unrestricted in [
            "https://ehr.example/org-b/bulk/manifest.json",
            "https://ehr.example/org-a-2/manifest.json",
            "https://ehr.example/",
            "https://other.example/org-a/manifest.json",
        ] {
            assert!(
                clients.permits(unrestricted, Some("client-c")),
                "{unrestricted}"
            );
            assert!(clients.permits(unrestricted, None), "{unrestricted}");
        }
    }

    #[test]
    fn provider_clients_cover_every_spelling_of_a_restricted_path() {
        let clients = ProviderClients::parse(["https://ehr.example/org-a=client-a"]).unwrap();
        for spelled in [
            "https://ehr.example/ORG-A/m.json",
            "https://ehr.example/Org-a",
            "https://ehr.example/org-%61/m.json",
            "https://ehr.example/org%2Da/m.json",
            "https://ehr.example/org%2da",
            "https://ehr.example//org-a/m.json",
            "https://ehr.example/org-a//m.json",
            "https://ehr.example/org-a;v=1/m.json",
            "https://ehr.example/org-a%2Fm.json",
            "https://ehr.example/org-b%2F..%2Forg-a/m.json",
            "https://ehr.example/org-b%5C..%5Corg-a/m.json",
            "https://ehr.example/org-b/..;/org-a/m.json",
            "https://ehr.example/org-b%252F..%252Forg-a/m.json",
            "https://ehr.example/org-%2561/m.json",
            "https://ehr.example/%2e%2e/org-a/m.json",
            "https://ehr.example/x/%2e%2e/org-a",
        ] {
            assert!(!clients.permits(spelled, Some("client-b")), "{spelled}");
            assert!(!clients.permits(spelled, None), "{spelled}");
            assert!(clients.permits(spelled, Some("client-a")), "{spelled}");
        }
        for unrestricted in [
            "https://ehr.example/org-b/m%20n.json",
            "https://ehr.example/org-ab",
            "https://ehr.example/org-a-2/m.json",
            "https://ehr.example/org-%62",
            "https://ehr.example/org-a%2D2/m.json",
            "https://ehr.example/org-b/%",
            "https://ehr.example/org-b/%zz",
        ] {
            assert!(
                clients.permits(unrestricted, Some("client-b")),
                "{unrestricted}"
            );
        }
    }

    #[test]
    fn provider_clients_a_spelling_that_reads_as_a_more_specific_location_decides_too() {
        let clients = ProviderClients::parse([
            "https://ehr.example=client-a|client-b",
            "https://ehr.example/org-a=client-a",
        ])
        .unwrap();
        assert!(clients.permits("https://ehr.example/org-b/m.json", Some("client-b")));
        assert!(!clients.permits("https://ehr.example/org-%61/m.json", Some("client-b")));
        assert!(!clients.permits("https://ehr.example//ORG-A/m.json", Some("client-b")));
        assert!(clients.permits("https://ehr.example/org-%61/m.json", Some("client-a")));
    }

    #[test]
    fn path_readings_decode_until_stable() {
        assert_eq!(path_readings("/a/b"), ["/a/b"]);
        assert_eq!(path_readings("/"), ["/"]);
        assert_eq!(path_readings("/A//b/"), ["/a/b"]);
        assert_eq!(
            path_readings("/x%252Fy"),
            ["/x%252fy", "/x%2fy", "/x/y"],
            "each decoding is a reading"
        );
        assert_eq!(path_readings("/a/../../b"), ["/b"]);
        assert_eq!(path_readings("/a;p=1/b;q"), ["/a/b"]);
        assert_eq!(
            path_readings("/a/..%2Fb"),
            ["/a/..%2fb", "/b"],
            "a server that does not decode reads the segment as written"
        );
    }

    #[test]
    fn provider_clients_the_most_specific_location_decides() {
        let clients = ProviderClients::parse([
            "https://ehr.example=client-a",
            "https://ehr.example/org-b=client-b",
        ])
        .unwrap();
        assert!(clients.permits("https://ehr.example/org-b/m.json", Some("client-b")));
        assert!(!clients.permits("https://ehr.example/org-b/m.json", Some("client-a")));
        assert!(clients.permits("https://ehr.example/org-a/m.json", Some("client-a")));
        assert!(!clients.permits("https://ehr.example/org-a/m.json", Some("client-b")));
        assert!(
            !clients.permits(
                "https://ehr.example/org-a/..%2Forg-b/m.json",
                Some("client-b")
            ),
            "a path that may be read as another one is decided by the origin entry"
        );
    }

    #[test]
    fn provider_clients_merge_entries_for_one_location() {
        let clients = ProviderClients::parse([
            "https://ehr.example/org-a=client-a",
            " https://EHR.example:443/org-a/ = client-b ",
            "",
        ])
        .unwrap();
        assert_eq!(clients.bindings.len(), 1);
        assert!(clients.permits("https://ehr.example/org-a/m.json", Some("client-a")));
        assert!(clients.permits("https://ehr.example/org-a/m.json", Some("client-b")));
        assert!(ProviderClients::parse(["", "  "]).unwrap().is_empty());
        assert!(
            ProviderClients::parse(Vec::<String>::new())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn provider_clients_refuse_malformed_entries() {
        for (entry, reason) in [
            ("https://p.example", "is not location=client1|client2"),
            ("https://p.example=", "names no client"),
            ("https://p.example=|", "names no client"),
            ("https://p.example/fhir?a=c1", "has a query or fragment"),
            ("https://p.example/a%2Fb=c1", "percent-encoded slash"),
            ("p.example=c1", "is not an absolute URL"),
            ("data:text/plain,hi=c1", "has no host"),
        ] {
            let err = ProviderClients::parse([entry]).expect_err(entry);
            assert!(err.contains(reason), "{entry}: {err}");
        }
    }

    #[test]
    fn provider_clients_refusal_names_the_location_and_never_the_query() {
        let clients = ProviderClients::parse(["https://ehr.example/org-a=client-a"]).unwrap();
        assert_eq!(
            clients.refusal(
                "https://ehr.example/org-a/m.json?sig=secret123",
                Some("client-a")
            ),
            None
        );
        let reason = clients
            .refusal(
                "https://ehr.example/org-a/m.json?sig=secret123",
                Some("client-c"),
            )
            .expect("an unlisted client is refused");
        assert!(reason.contains("https://ehr.example/org-a"), "{reason}");
        assert!(reason.contains("'client-c'"), "{reason}");
        assert!(
            reason.contains("HFS_BULK_SUBMIT_PROVIDER_CLIENTS"),
            "{reason}"
        );
        assert!(!reason.contains("client-a"), "{reason}");
        assert!(!reason.contains("secret123"), "{reason}");

        let reason = clients
            .refusal("https://ehr.example/org-a/m.json", None)
            .expect("no client is refused");
        assert!(reason.contains("no authenticated client"), "{reason}");
    }

    #[test]
    fn provider_clients_require_reports_the_location_and_the_owner() {
        let clients = ProviderClients::parse(["https://ehr.example/org-a=client-a"]).unwrap();
        assert_eq!(
            clients.require("https://ehr.example/org-a/m.json", Some("client-a")),
            Ok(())
        );
        assert_eq!(
            clients.require("https://ehr.example/org-b/m.json", None),
            Ok(())
        );
        assert_eq!(
            clients.require("https://ehr.example/org-a/m.json?sig=1", Some("client-c")),
            Err(FileTokenError::UnboundClient {
                location: "https://ehr.example/org-a".to_string(),
                client: Some("client-c".to_string()),
            })
        );
        assert_eq!(
            clients.require("https://ehr.example/org-a/m.json", None),
            Err(FileTokenError::UnboundClient {
                location: "https://ehr.example/org-a".to_string(),
                client: None,
            })
        );
    }
}

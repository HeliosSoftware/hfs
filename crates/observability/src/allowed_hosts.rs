//! Refusal of requests addressed to a host name the server does not answer to.
//!
//! A server bound to a loopback address is reachable only from its own
//! machine, but a browser on that machine can be pointed at it by DNS
//! rebinding: a page loaded from an attacker's name keeps its origin while
//! the name is re-resolved to `127.0.0.1`. Its requests are then same-origin
//! as far as the browser knows, so `Origin` and `Sec-Fetch-Site` say nothing
//! is wrong. The `Host` header still carries the attacker's name, and that is
//! what this check reads.
//!
//! A request whose `Host` (or, without that header, the authority of its
//! request target, which is where HTTP/2 `:authority` arrives) names a host
//! outside the allow-list is refused with `421`. Ports are not compared. A
//! request that names no host at all did not come from a browser and is let
//! through.
//!
//! Each server builds its [`AllowedHosts`] from its own settings
//! (`HFS_ALLOWED_HOSTS`, `HTS_ALLOWED_HOSTS`, `SOF_ALLOWED_HOSTS`,
//! `FHIRPATH_ALLOWED_HOSTS`: comma-separated names, `*` for no check). Left
//! empty, the check is in force only when the bind host is a loopback
//! address, and is off for any other bind. Whenever it is in force, the
//! loopback names (`localhost`, names under `.localhost`, `127.0.0.0/8`,
//! `[::1]`, `[::ffff:127.0.0.1]`) are allowed as well, and so is the host of
//! the public base URL of a server that has one.
//!
//! The `421` body is the server's own: [`guard`] and [`refuse_unknown_hosts`]
//! take the function that builds it.

use std::net::{IpAddr, Ipv6Addr};
use std::sync::Arc;

use axum::Router;
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;
use http::header;
use http::uri::Authority;

/// The host names requests may be addressed to, or no restriction.
#[derive(Debug, Clone)]
pub struct AllowedHosts(Option<Arc<Vec<String>>>);

impl AllowedHosts {
    /// Builds the allow-list from the bind host, the configured list and the
    /// public base URL of a server that has one.
    ///
    /// `*` anywhere in `allowed_hosts` lifts the restriction. An empty list
    /// restricts a loopback `bind_host` to the loopback names and the host of
    /// `base_url`, and leaves any other bind unrestricted.
    pub fn new(bind_host: &str, allowed_hosts: &str, base_url: Option<&str>) -> Self {
        if allowed_hosts.split(',').any(|entry| entry.trim() == "*") {
            return Self(None);
        }
        let mut names: Vec<String> = allowed_hosts
            .split(',')
            .filter_map(normalise_host)
            .collect();
        if names.is_empty() && !is_loopback_bind(bind_host) {
            return Self(None);
        }
        if let Some(name) = base_url.and_then(base_url_host) {
            names.push(name);
        }
        Self(Some(Arc::new(names)))
    }

    /// Whether any host name is refused.
    pub fn is_enforced(&self) -> bool {
        self.0.is_some()
    }

    /// Whether a request addressed to `host` (a `Host` header value, with or
    /// without a port) is accepted.
    pub fn allows(&self, host: &str) -> bool {
        let Some(names) = &self.0 else {
            return true;
        };
        normalise_host(host).is_some_and(|host| is_loopback_name(&host) || names.contains(&host))
    }

    /// Whether `request` is accepted: its `Host` header is read, or without
    /// that header the authority of its request target. A request that names
    /// no host is accepted.
    pub fn allows_request<B>(&self, request: &http::Request<B>) -> bool {
        if !self.is_enforced() {
            return true;
        }
        if let Some(value) = request.headers().get(header::HOST) {
            return value.to_str().is_ok_and(|host| self.allows(host));
        }
        request
            .uri()
            .authority()
            .is_none_or(|authority| self.allows(authority.as_str()))
    }
}

/// The host of `value` without its port, lowercase, without a trailing dot,
/// an IPv6 address in brackets. `None` when `value` is not a host.
fn normalise_host(value: &str) -> Option<String> {
    let value = value.trim();
    if let Ok(address) = value.parse::<Ipv6Addr>() {
        return Some(format!("[{address}]"));
    }
    let authority = value.parse::<Authority>().ok()?;
    let host = authority.host();
    if let Some(address) = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    {
        let address = address.parse::<Ipv6Addr>().ok()?;
        return Some(format!("[{address}]"));
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

fn base_url_host(base_url: &str) -> Option<String> {
    let (_, rest) = base_url.split_once("://")?;
    normalise_host(rest.split(['/', '?', '#']).next()?)
}

/// Whether `host` is a literal loopback address, an IPv4-mapped one
/// (`::ffff:127.0.0.1`) included (#3692).
fn loopback_address(host: &str) -> bool {
    let host = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host);
    host.parse::<IpAddr>()
        .is_ok_and(|address| address.to_canonical().is_loopback())
}

/// Whether a normalised host can only ever name this machine.
fn is_loopback_name(host: &str) -> bool {
    host == "localhost" || host.ends_with(".localhost") || loopback_address(host)
}

fn is_loopback_bind(bind_host: &str) -> bool {
    let bind_host = bind_host.trim();
    bind_host.eq_ignore_ascii_case("localhost") || loopback_address(bind_host)
}

/// Middleware: answers a request addressed to a host outside `allowed` with
/// `refusal()`, which is expected to be a `421`.
pub async fn refuse_unknown_hosts(
    allowed: AllowedHosts,
    refusal: fn() -> Response,
    request: Request,
    next: Next,
) -> Response {
    if allowed.allows_request(&request) {
        return next.run(request).await;
    }
    refusal()
}

/// Wraps every route of `router` in [`refuse_unknown_hosts`].
pub fn guard(router: Router, allowed: AllowedHosts, refusal: fn() -> Response) -> Router {
    router.layer(axum::middleware::from_fn(move |request, next| {
        refuse_unknown_hosts(allowed.clone(), refusal, request, next)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_loopback_bind_answers_to_loopback_names_and_the_base_url_host_only() {
        let allowed = AllowedHosts::new("127.0.0.1", "", Some("https://fhir.example/base"));
        assert!(allowed.is_enforced());
        for host in [
            "localhost",
            "localhost:8080",
            "LOCALHOST:8080",
            "localhost.",
            "tenant.localhost:8080",
            "127.0.0.1",
            "127.0.0.1:8080",
            "127.8.9.10",
            "[::1]",
            "[::1]:8080",
            "[0:0:0:0:0:0:0:1]:8080",
            "[::ffff:127.0.0.1]",
            "[::ffff:127.0.0.1]:8080",
            "[::FFFF:7f00:1]:8080",
            "fhir.example",
            "FHIR.example:443",
        ] {
            assert!(allowed.allows(host), "{host}");
        }
        for host in [
            "rebind.attacker.example:8080",
            "localhost.attacker.example",
            "notlocalhost",
            "sub.fhir.example",
            "10.0.0.5:8080",
            "[2001:db8::1]:8080",
            "[::ffff:10.0.0.1]:8080",
            "",
            "two words",
        ] {
            assert!(!allowed.allows(host), "{host}");
        }
    }

    #[test]
    fn a_loopback_bind_without_a_base_url_answers_to_loopback_names_only() {
        let allowed = AllowedHosts::new("127.0.0.1", "", None);
        assert!(allowed.is_enforced());
        for host in ["localhost:8090", "127.0.0.1", "[::1]:8090"] {
            assert!(allowed.allows(host), "{host}");
        }
        for host in ["rebind.attacker.example:8090", "fhir.example", "10.0.0.5"] {
            assert!(!allowed.allows(host), "{host}");
        }
    }

    #[test]
    fn every_loopback_bind_form_is_recognised() {
        for bind in [
            "127.0.0.1",
            "127.0.0.2",
            "::1",
            "[::1]",
            "localhost",
            "::ffff:127.0.0.1",
            "[::ffff:127.0.0.1]",
            "::ffff:7f00:1",
        ] {
            assert!(AllowedHosts::new(bind, "", None).is_enforced(), "{bind}");
        }
    }

    #[test]
    fn another_bind_is_unrestricted_until_hosts_are_listed() {
        for bind in [
            "0.0.0.0",
            "::",
            "10.0.0.5",
            "::ffff:10.0.0.1",
            "hfs.internal",
        ] {
            let allowed = AllowedHosts::new(bind, "", Some("http://localhost:8080"));
            assert!(!allowed.is_enforced(), "{bind}");
            assert!(allowed.allows("rebind.attacker.example"));
        }

        let listed = AllowedHosts::new("0.0.0.0", "fhir.example, Api.Example:8443 ,::1", None);
        assert!(listed.is_enforced());
        assert!(listed.allows("fhir.example:8080"));
        assert!(listed.allows("api.example"));
        assert!(listed.allows("localhost:8080"));
        assert!(!listed.allows("rebind.attacker.example"));
    }

    #[test]
    fn a_star_lifts_the_restriction() {
        for setting in ["*", " * ", "fhir.example,*"] {
            let allowed = AllowedHosts::new("127.0.0.1", setting, None);
            assert!(!allowed.is_enforced(), "{setting}");
            assert!(allowed.allows("rebind.attacker.example"));
        }
    }

    #[test]
    fn a_request_is_judged_by_its_host_header_then_by_its_target() {
        let allowed = AllowedHosts::new("127.0.0.1", "", None);
        let request = |uri: &str, host: Option<&str>| {
            let mut request = http::Request::get(uri);
            if let Some(host) = host {
                request = request.header(header::HOST, host);
            }
            request.body(()).unwrap()
        };
        assert!(allowed.allows_request(&request("/health", None)));
        assert!(allowed.allows_request(&request("/health", Some("localhost:8080"))));
        assert!(!allowed.allows_request(&request("/health", Some("rebind.attacker.example"))));
        assert!(!allowed.allows_request(&request("http://rebind.attacker.example/health", None)));
        assert!(allowed.allows_request(&request("http://127.0.0.1:8080/health", None)));
        assert!(!allowed.allows_request(&request(
            "http://127.0.0.1:8080/health",
            Some("rebind.attacker.example")
        )));
        assert!(
            AllowedHosts::new("0.0.0.0", "", None)
                .allows_request(&request("/health", Some("rebind.attacker.example")))
        );
    }
}

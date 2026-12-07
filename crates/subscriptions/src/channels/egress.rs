//! Egress rules shared by the HTTP channels (rest-hook and FHIR Messaging).
//!
//! The endpoint of a Subscription is written by whoever can write the
//! resource, so a delivery is a request the server makes on that principal's
//! behalf. Unless private endpoints are allowed
//! (`HFS_SUBSCRIPTION_ALLOW_PRIVATE_ENDPOINTS=true`, local development and
//! CI), three rules keep it away from the server's own network:
//!
//! 1. An endpoint whose host is a literal loopback / private / link-local /
//!    shared / unspecified address is refused before any request is made
//!    ([`check_endpoint_host`]).
//! 2. A DNS name is checked at connect time: the client resolves through
//!    [`PublicOnlyResolver`], which drops every such address, so a name that
//!    points inward (`localhost`, an internal record, a rebinding name) has
//!    nothing left to connect to.
//! 3. Redirects are never followed, whatever the setting: a redirect would
//!    move the request, and the Subscription's headers with it, to a host
//!    nobody checked.
//!
//! With `HTTP_PROXY`, `HTTPS_PROXY` or `ALL_PROXY` set, the client hands a DNS
//! name to the proxy and never resolves it, so rule 2 does not see it. While
//! a proxy is set ([`ProxyHosts`]), a name is resolved here before the
//! delivery and refused when any address it resolves to is such an address
//! ([`check_endpoint_resolution`]): the proxy, not this check, picks the
//! address it connects to, so a name carrying both a public and a private
//! record is refused (#3509). The proxy resolves it again, so a name only
//! the proxy can resolve, or one that answers differently the second time,
//! is the proxy's to refuse. The proxy's own host is the operator's
//! choice and is resolved without the filter.

use std::error::Error as StdError;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use helios_persistence::core::bulk_submit_input::redact_url;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::{Client, Url};

/// How long a check made ahead of a proxied delivery waits for the system
/// resolver before leaving the name to the proxy.
const NAME_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// The variables the HTTP client reads a proxy from, in the order it reads
/// each pair.
const PROXY_VARIABLES: [[&str; 2]; 3] = [
    ["HTTP_PROXY", "http_proxy"],
    ["HTTPS_PROXY", "https_proxy"],
    ["ALL_PROXY", "all_proxy"],
];

/// The hosts of the proxies named in the process environment. Empty when no
/// proxy is set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ProxyHosts(Vec<String>);

impl ProxyHosts {
    fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let mut hosts = Vec::new();
        for names in PROXY_VARIABLES {
            let host = names
                .iter()
                .find_map(|name| lookup(name))
                .and_then(|value| proxy_host(&value));
            if let Some(host) = host.filter(|host| !hosts.contains(host)) {
                hosts.push(host);
            }
        }
        Self(hosts)
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn contains(&self, host: &str) -> bool {
        self.0.iter().any(|proxy| proxy.eq_ignore_ascii_case(host))
    }
}

/// The host of a proxy setting, which may omit the scheme (`proxy:3128`).
fn proxy_host(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let url = if value.contains("://") {
        Url::parse(value)
    } else {
        Url::parse(&format!("http://{value}"))
    }
    .ok()?;
    let host = url.host_str()?;
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    Some(host.to_ascii_lowercase())
}

/// Whether the process environment names a proxy, so that deliveries hand
/// their endpoint's name to it unresolved.
pub(crate) fn proxy_is_set() -> bool {
    !ProxyHosts::from_env().is_empty()
}

/// Build the HTTP client a channel delivers with. Redirects are never
/// followed; unless `private_endpoints_allowed`, names are resolved through
/// [`PublicOnlyResolver`], the host of a proxy named in the environment
/// excepted.
pub(crate) fn build_client(private_endpoints_allowed: bool) -> Client {
    let mut builder = Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none());
    if !private_endpoints_allowed {
        builder = builder.dns_resolver(Arc::new(PublicOnlyResolver {
            proxies: ProxyHosts::from_env(),
        }));
    }
    builder.build().expect("failed to build HTTP client")
}

/// Whether `ip` is an address a delivery must not reach by default:
/// loopback, private, link-local, shared (CGNAT) or unspecified, including
/// the IPv4-mapped IPv6 form of each.
pub(crate) fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_blocked_v4(v4),
            None => v6.is_loopback() || v6.is_unspecified() || is_v6_private_or_link(&v6),
        },
    }
}

fn is_blocked_v4(v4: Ipv4Addr) -> bool {
    // 100.64.0.0/10 — shared address space (RFC 6598), used for carrier NAT
    // and by cloud providers for internal services.
    let shared = v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64;
    v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified() || shared
}

fn is_v6_private_or_link(addr: &Ipv6Addr) -> bool {
    let segments = addr.segments();
    // fc00::/7 — Unique Local Addresses (RFC 4193)
    let unique_local = (segments[0] & 0xfe00) == 0xfc00;
    // fe80::/10 — Link-Local Addresses
    let link_local = (segments[0] & 0xffc0) == 0xfe80;
    unique_local || link_local
}

/// Whether a Subscription's `channel.header` entry is skipped on delivery.
/// `Host` decides which backend answers on an origin that routes by it, so
/// the endpoint check above, and the credential check that picks which
/// receivers get the server's bearer token, would judge one host while
/// another answered. The rest would reframe the request (`Content-Length`,
/// `Transfer-Encoding`) or are hop-by-hop. The forwarding and rewrite
/// headers (`Forwarded`, `X-Forwarded-*`, `X-Real-IP`, `X-Original-URL`,
/// `X-Rewrite-URL` and the method overrides) are refused for the same reason
/// as `Host`: a proxy or framework in front of the receiver reads the host,
/// client address, path or method from them. Credentials (`Authorization`,
/// API keys) stay allowed: carrying them is what the element is for.
pub(crate) fn is_refused_delivery_header(name: &str) -> bool {
    let name = name.trim();
    [
        "host",
        "content-length",
        "transfer-encoding",
        "connection",
        "keep-alive",
        "te",
        "trailer",
        "upgrade",
        "forwarded",
        "x-real-ip",
        "x-original-url",
        "x-rewrite-url",
        "x-http-method-override",
        "x-method-override",
        "x-http-method",
    ]
    .iter()
    .any(|refused| name.eq_ignore_ascii_case(refused))
        || ["proxy-", "x-forwarded-"]
            .iter()
            .any(|prefix| starts_with_ignore_ascii_case(name, prefix))
}

/// Compares bytes: a `str` slice panics when the prefix length falls inside
/// a character.
fn starts_with_ignore_ascii_case(name: &str, prefix: &str) -> bool {
    name.as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

/// Inspect the receiver URL and return a rejection reason if it does not
/// parse or its host is a literal blocked address. DNS names pass here and
/// are checked when the client resolves them.
pub(crate) fn check_endpoint_host(endpoint: &str) -> Option<String> {
    let url = match Url::parse(endpoint) {
        Ok(u) => u,
        Err(_) => {
            return Some(format!("invalid endpoint URL: {}", redact_url(endpoint)));
        }
    };

    // The parser has already normalised an IPv4 host (`0x7f.1`, `2130706433`)
    // to dotted form; an IPv6 host comes back in brackets.
    let host = url.host_str()?;
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let ip: IpAddr = host.parse().ok()?; // a DNS name: checked at connect time

    is_blocked_ip(ip).then(|| {
        format!(
            "endpoint host {ip} is a private/loopback IP; set HFS_SUBSCRIPTION_ALLOW_PRIVATE_ENDPOINTS=true to allow"
        )
    })
}

/// With a proxy set, resolve the endpoint's name here and return a rejection
/// reason if any address it resolves to is blocked. Without a proxy this is
/// `None`: the client's own resolver refuses such a name when it connects.
pub(crate) async fn check_endpoint_resolution(endpoint: &str) -> Option<String> {
    check_endpoint_resolution_when(proxy_is_set(), endpoint).await
}

/// A name that does not resolve here, or not within [`NAME_CHECK_TIMEOUT`],
/// is not refused: a proxy may be the only resolver that knows it.
async fn check_endpoint_resolution_when(proxied: bool, endpoint: &str) -> Option<String> {
    if !proxied {
        return None;
    }
    let url = Url::parse(endpoint).ok()?;
    let host = url.host_str()?;
    if host.starts_with('[') || host.parse::<IpAddr>().is_ok() {
        return None; // a literal address: checked by `check_endpoint_host`
    }
    let lookup = tokio::net::lookup_host((host, 0));
    let resolved: Vec<SocketAddr> = match tokio::time::timeout(NAME_CHECK_TIMEOUT, lookup).await {
        Ok(Ok(addrs)) => addrs.collect(),
        _ => return None,
    };
    any_blocked(&resolved).then(|| {
        BlockedResolution {
            host: host.to_string(),
        }
        .to_string()
    })
}

/// Whether any of the addresses a name resolved to is blocked. This is the
/// rule ahead of a proxied delivery, where the proxy picks the address it
/// connects to. [`PublicOnlyResolver`] serves the direct path, where the
/// connection goes to an address that passed, and refuses a name only when
/// every address is blocked. No address at all is not a refusal.
fn any_blocked(addrs: &[SocketAddr]) -> bool {
    addrs.iter().any(|addr| is_blocked_ip(addr.ip()))
}

/// The reason a request failed because its endpoint's name resolved only to
/// blocked addresses, if that is why it failed. Such a failure is permanent:
/// retrying resolves the same name.
pub(crate) fn blocked_resolution(error: &reqwest::Error) -> Option<String> {
    let mut source: Option<&(dyn StdError + 'static)> = error.source();
    while let Some(e) = source {
        if let Some(blocked) = e.downcast_ref::<BlockedResolution>() {
            return Some(blocked.to_string());
        }
        source = e.source();
    }
    None
}

/// A name resolved, but to nothing a delivery may reach.
#[derive(Debug)]
struct BlockedResolution {
    host: String,
}

impl fmt::Display for BlockedResolution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "endpoint host {} resolves to a private/loopback IP; set HFS_SUBSCRIPTION_ALLOW_PRIVATE_ENDPOINTS=true to allow",
            self.host
        )
    }
}

impl StdError for BlockedResolution {}

/// Resolves through the system resolver and drops every blocked address, so
/// the connection can only go to an address that passed the check: there is
/// no second lookup between check and connect for a rebinding name to win.
/// The host of a proxy is not filtered: with a proxy set it is the only name
/// the client resolves, and where it lives is the operator's choice.
struct PublicOnlyResolver {
    proxies: ProxyHosts,
}

impl Resolve for PublicOnlyResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let is_proxy = self.proxies.contains(name.as_str());
        Box::pin(async move {
            let host = name.as_str().to_string();
            let resolved: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let allowed: Vec<SocketAddr> = resolved
                .iter()
                .copied()
                .filter(|addr| is_proxy || !is_blocked_ip(addr.ip()))
                .collect();
            if allowed.is_empty() && !resolved.is_empty() {
                return Err(Box::new(BlockedResolution { host }) as Box<dyn StdError + Send + Sync>);
            }
            Ok(Box::new(allowed.into_iter()) as Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocked_addresses_cover_every_inward_range() {
        for blocked in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.254",
            "0.0.0.0",
            "::1",
            "::",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
        ] {
            assert!(is_blocked_ip(blocked.parse().unwrap()), "{blocked}");
        }
        for public in [
            "93.184.216.34",
            "100.63.255.255",
            "100.128.0.1",
            "2606:4700::1",
        ] {
            assert!(!is_blocked_ip(public.parse().unwrap()), "{public}");
        }
    }

    #[test]
    fn literal_hosts_are_checked_in_every_spelling() {
        for endpoint in [
            "http://127.0.0.1:8080/x",
            "http://[::1]:8080/x",
            "http://[::ffff:127.0.0.1]/x",
            // The URL parser normalises these to 127.0.0.1.
            "http://2130706433/x",
            "http://0x7f.1/x",
            "http://169.254.169.254/latest/meta-data",
        ] {
            let reason = check_endpoint_host(endpoint);
            assert!(
                reason
                    .as_deref()
                    .is_some_and(|r| r.contains("private/loopback")),
                "{endpoint}: {reason:?}"
            );
        }
        assert_eq!(check_endpoint_host("https://receiver.example.org/x"), None);
        assert_eq!(check_endpoint_host("https://93.184.216.34/x"), None);
    }

    #[test]
    fn routing_and_framing_headers_are_refused_whatever_their_case() {
        for name in [
            "Host",
            " host ",
            "Content-Length",
            "Transfer-Encoding",
            "Connection",
            "Keep-Alive",
            "TE",
            "Trailer",
            "Upgrade",
            "Proxy-Authorization",
            "Forwarded",
            "X-Forwarded-For",
            "X-Forwarded-Host",
            "x-forwarded-proto",
            "X-Forwarded-Port",
            "X-Forwarded-Prefix",
            "X-FORWARDED-SERVER",
            "X-Real-IP",
            "X-Original-URL",
            "X-Rewrite-URL",
            " x-http-method-override ",
            "X-Method-Override",
            "X-HTTP-Method",
        ] {
            assert!(is_refused_delivery_header(name), "{name}");
        }
        for name in [
            "Authorization",
            "X-Api-Key",
            "X-Proxy-Hint",
            "Accept",
            "Hostname",
            "Proxy",
            "X-Forwarded",
            "X-Forwardedfor",
            "Forwarded-For",
            "X-Real-IP-Hint",
            "X-Request-Id",
            // Byte 6 is inside the `é`: this must not panic.
            "abcde\u{e9}",
            "proxy\u{e9}-x",
            // Byte 12 is inside the `é`.
            "x-forwarded\u{e9}",
        ] {
            assert!(!is_refused_delivery_header(name), "{name}");
        }
    }

    #[tokio::test]
    async fn a_name_that_resolves_inward_is_refused_at_connect_time() {
        let server = wiremock::MockServer::start().await;
        let endpoint = format!("http://localhost:{}/x", server.address().port());

        let error = build_client(false)
            .post(&endpoint)
            .send()
            .await
            .expect_err("localhost must not be reachable");
        let reason = blocked_resolution(&error).expect("blocked resolution");
        assert!(reason.contains("localhost"), "{reason}");
        assert!(server.received_requests().await.unwrap().is_empty());

        // The same name is reachable once private endpoints are allowed.
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let response = build_client(true).post(&endpoint).send().await.unwrap();
        assert!(response.status().is_success());
    }

    fn proxies(variables: &[(&str, &str)]) -> ProxyHosts {
        ProxyHosts::from_lookup(|name| {
            variables
                .iter()
                .find(|(variable, _)| *variable == name)
                .map(|(_, value)| value.to_string())
        })
    }

    #[test]
    fn proxy_hosts_are_read_from_every_proxy_variable() {
        assert!(proxies(&[]).is_empty());
        assert!(proxies(&[("HTTP_PROXY", "  ")]).is_empty());
        assert!(proxies(&[("NO_PROXY", "internal.example")]).is_empty());

        let set = proxies(&[
            ("HTTP_PROXY", "http://Proxy-Int:3128"),
            ("https_proxy", "user:secret@secure-proxy.example:8443"),
            ("ALL_PROXY", "socks5://10.99.0.20:1080"),
        ]);
        assert!(!set.is_empty());
        for host in [
            "proxy-int",
            "PROXY-INT",
            "secure-proxy.example",
            "10.99.0.20",
        ] {
            assert!(set.contains(host), "{host}");
        }
        assert!(!set.contains("internal-fhir"));
    }

    #[tokio::test]
    async fn through_a_proxy_a_name_that_resolves_inward_is_refused_before_the_delivery() {
        let inward = "http://localhost:9/hook";
        let reason = check_endpoint_resolution_when(true, inward)
            .await
            .expect("localhost resolves inward");
        assert!(reason.contains("localhost"), "{reason}");
        assert!(reason.contains("private/loopback IP"), "{reason}");

        // Without a proxy the client's resolver is what refuses the name.
        assert_eq!(check_endpoint_resolution_when(false, inward).await, None);
        // A name this host cannot resolve is left to the proxy, and a literal
        // address is judged by `check_endpoint_host`.
        for endpoint in [
            "http://receiver.invalid/hook",
            "http://127.0.0.1:9/hook",
            "http://[::1]:9/hook",
            "not a url",
        ] {
            assert_eq!(
                check_endpoint_resolution_when(true, endpoint).await,
                None,
                "{endpoint}"
            );
        }
    }

    fn addrs(ips: &[&str]) -> Vec<SocketAddr> {
        ips.iter()
            .map(|ip| SocketAddr::new(ip.parse().unwrap(), 0))
            .collect()
    }

    #[test]
    fn ahead_of_a_proxied_delivery_one_blocked_address_refuses_the_name() {
        for mixed in [
            ["93.184.216.34", "10.0.0.5"],
            ["10.0.0.5", "93.184.216.34"],
            ["2606:4700::1", "::1"],
            ["93.184.216.34", "169.254.169.254"],
            ["93.184.216.34", "::ffff:127.0.0.1"],
        ] {
            assert!(any_blocked(&addrs(&mixed)), "{mixed:?}");
        }
        assert!(any_blocked(&addrs(&["127.0.0.1", "::1"])));
        assert!(any_blocked(&addrs(&["192.168.1.1"])));

        assert!(!any_blocked(&addrs(&["93.184.216.34", "2606:4700::1"])));
        assert!(!any_blocked(&addrs(&["8.8.8.8"])));
        // A name that resolved to nothing is left to the proxy.
        assert!(!any_blocked(&addrs(&[])));
    }

    /// The proxy is reached although its name resolves to loopback, and it is
    /// handed the endpoint's name unresolved: what the check ahead of the
    /// delivery exists for.
    #[tokio::test]
    async fn the_proxy_host_is_resolved_without_the_filter() {
        let proxy = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(200))
            .mount(&proxy)
            .await;
        let proxy_url = format!("http://localhost:{}", proxy.address().port());
        let client = |proxies: ProxyHosts| {
            Client::builder()
                .dns_resolver(Arc::new(PublicOnlyResolver { proxies }))
                .proxy(reqwest::Proxy::all(proxy_url.as_str()).unwrap())
                .build()
                .unwrap()
        };

        let error = client(ProxyHosts::default())
            .post("http://receiver.invalid/hook")
            .send()
            .await
            .expect_err("an unexempted proxy on loopback is not reachable");
        assert!(blocked_resolution(&error).is_some(), "{error:?}");
        assert!(proxy.received_requests().await.unwrap().is_empty());

        let response = client(proxies(&[("HTTP_PROXY", proxy_url.as_str())]))
            .post("http://receiver.invalid/hook")
            .send()
            .await
            .expect("the proxy is reached");
        assert!(response.status().is_success());
        assert_eq!(proxy.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn redirects_are_not_followed() {
        let target = wiremock::MockServer::start().await;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(
                wiremock::ResponseTemplate::new(307)
                    .insert_header("Location", format!("{}/elsewhere", target.uri())),
            )
            .mount(&server)
            .await;

        let response = build_client(true)
            .post(format!("{}/x", server.uri()))
            .header("X-Api-Key", "k")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 307);
        assert!(target.received_requests().await.unwrap().is_empty());
    }
}

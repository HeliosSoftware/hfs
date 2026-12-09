//! Where `$bulk-submit` may connect when the operator has not listed its Data
//! Providers in `HFS_BULK_SUBMIT_TRUSTED_PROVIDERS`.
//!
//! The manifest URL, the OAuth metadata URL, the token endpoint that document
//! names and every file URL come from the submitter, so each request is one
//! the server makes on the submitter's behalf. Unless
//! `HFS_BULK_SUBMIT_ALLOW_PRIVATE_NETWORKS=true`, none of them may reach a
//! loopback, private, link-local, shared (CGNAT) or unspecified address:
//!
//! 1. A URL whose host is such an address literally is refused before any
//!    request is sent ([`url_is_blocked`]), on the first request and on
//!    every redirect hop.
//! 2. A DNS name is resolved through [`PublicOnlyResolver`], which drops every
//!    such address, so the connection can only go to an address that passed
//!    the check: there is no second lookup for a rebinding name to win.
//!
//! With `HTTP_PROXY`, `HTTPS_PROXY` or `ALL_PROXY` set, the client hands a DNS
//! name to the proxy and never resolves it, so rule 2 does not see it. While
//! a proxy is set ([`ProxyHosts`]):
//!
//! - a name is resolved here before the request is sent and before a redirect
//!   to another host is followed, and refused when any address it resolves
//!   to is such an address ([`name_resolves_inward`]): the proxy, not this
//!   check, picks the address it connects to, so a name carrying both a
//!   public and a private record is refused (#3509). The proxy resolves the
//!   name again, so a name only the proxy can resolve, or one that answers
//!   differently the second time, is the proxy's to refuse;
//! - the proxy's own host is the operator's choice and is resolved without
//!   the filter.
//!
//! A listed provider is the operator's own choice, and the list already
//! confines every request to it, so with a list configured these rules do not
//! apply.

use std::error::Error as StdError;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use url::{Host, Url};

/// How long a check made ahead of a proxied request waits for the system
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
pub(crate) struct ProxyHosts(Vec<String>);

impl ProxyHosts {
    /// Reads `HTTP_PROXY`, `HTTPS_PROXY` and `ALL_PROXY` (and their lowercase
    /// forms) from the process environment.
    pub(crate) fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// [`Self::from_env`] over any source of variables.
    pub(crate) fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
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

    /// `true` when no proxy is set.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether `host` is the host of a proxy.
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
    match url.host()? {
        Host::Domain(name) => Some(name.to_ascii_lowercase()),
        Host::Ipv4(v4) => Some(v4.to_string()),
        Host::Ipv6(v6) => Some(v6.to_string()),
    }
}

/// The DNS name `url` is addressed to, when its host is one.
pub(crate) fn dns_name(url: &Url) -> Option<&str> {
    match url.host() {
        Some(Host::Domain(name)) => Some(name),
        _ => None,
    }
}

/// Whether any of the addresses a name resolved to is blocked. This is the
/// rule ahead of a proxied request, where the proxy picks the address it
/// connects to. [`PublicOnlyResolver`] serves the direct path, where the
/// connection goes to an address that passed, and refuses a name only when
/// every address is blocked. No address at all is not a refusal.
fn any_blocked(addrs: impl IntoIterator<Item = SocketAddr>) -> bool {
    addrs.into_iter().any(|addr| is_blocked_ip(addr.ip()))
}

/// Whether `host` resolves here to at least one blocked address. A name that
/// does not resolve, or not within [`NAME_CHECK_TIMEOUT`], is not refused: a
/// proxy may be the only resolver that knows it.
pub(crate) async fn name_resolves_inward(host: &str) -> bool {
    match tokio::time::timeout(NAME_CHECK_TIMEOUT, tokio::net::lookup_host((host, 0))).await {
        Ok(Ok(addrs)) => any_blocked(addrs),
        _ => false,
    }
}

/// [`name_resolves_inward`] for a caller that cannot await, the redirect
/// policy. The lookup runs on its own thread; the caller waits for it at
/// most [`NAME_CHECK_TIMEOUT`].
pub(crate) fn name_resolves_inward_blocking(host: &str) -> bool {
    let (sender, receiver) = std::sync::mpsc::channel();
    let name = host.to_string();
    std::thread::spawn(move || {
        let resolved = (name.as_str(), 0)
            .to_socket_addrs()
            .map(|addrs| addrs.collect::<Vec<SocketAddr>>());
        let _ = sender.send(resolved);
    });
    match receiver.recv_timeout(NAME_CHECK_TIMEOUT) {
        Ok(Ok(addrs)) => any_blocked(addrs),
        _ => false,
    }
}

/// Why a URL was refused, after the URL itself.
pub(crate) const REFUSED_DESTINATION: &str = "is not a permitted destination: loopback, private and link-local addresses are refused unless HFS_BULK_SUBMIT_ALLOW_PRIVATE_NETWORKS=true or the origin is listed in HFS_BULK_SUBMIT_TRUSTED_PROVIDERS";

/// Whether `ip` is an address a submitter-chosen request must not reach:
/// loopback, private, link-local, shared (CGNAT), `0.0.0.0/8` or unspecified,
/// including the IPv4-mapped IPv6 form of each.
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
    let [first, second, ..] = v4.octets();
    // 100.64.0.0/10, shared address space (RFC 6598): carrier NAT, and the
    // range some clouds put internal services in.
    let shared = first == 100 && (second & 0xc0) == 64;
    // 0.0.0.0/8, "this network": Linux connects 0.0.0.0 to the local host.
    let this_network = first == 0;
    v4.is_loopback() || v4.is_private() || v4.is_link_local() || shared || this_network
}

fn is_v6_private_or_link(addr: &Ipv6Addr) -> bool {
    let first = addr.segments()[0];
    // fc00::/7, unique local addresses (RFC 4193).
    let unique_local = (first & 0xfe00) == 0xfc00;
    // fe80::/10, link-local addresses.
    let link_local = (first & 0xffc0) == 0xfe80;
    unique_local || link_local
}

/// Whether the host of `url` is a literal blocked address. A DNS name passes
/// here and is checked when [`PublicOnlyResolver`] resolves it. The URL
/// parser has already normalised an IPv4 host spelled `0x7f.1` or
/// `2130706433` to dotted form.
pub(crate) fn url_is_blocked(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(v4)) => is_blocked_ip(IpAddr::V4(v4)),
        Some(Host::Ipv6(v6)) => is_blocked_ip(IpAddr::V6(v6)),
        Some(Host::Domain(_)) | None => false,
    }
}

/// A name resolved, but only to addresses a request may not reach.
#[derive(Debug)]
pub(crate) struct BlockedResolution {
    host: String,
}

impl fmt::Display for BlockedResolution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {REFUSED_DESTINATION}", self.host)
    }
}

impl StdError for BlockedResolution {}

/// Whether `error` failed because its host resolved only to blocked
/// addresses. Such a failure is permanent: a retry resolves the same name.
pub(crate) fn is_blocked_resolution(error: &reqwest::Error) -> bool {
    let mut source: Option<&(dyn StdError + 'static)> = error.source();
    while let Some(e) = source {
        if e.downcast_ref::<BlockedResolution>().is_some() {
            return true;
        }
        source = e.source();
    }
    false
}

/// Resolves through the system resolver and drops every blocked address,
/// except for the host of a proxy: with a proxy set that is the only name the
/// client resolves, and where it lives is the operator's choice.
pub(crate) struct PublicOnlyResolver {
    proxies: ProxyHosts,
}

impl PublicOnlyResolver {
    /// A resolver that leaves the addresses of `proxies` unfiltered.
    pub(crate) fn new(proxies: ProxyHosts) -> Self {
        Self { proxies }
    }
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
            "127.255.255.254",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.254",
            "0.0.0.0",
            "0.1.2.3",
            "::1",
            "::",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
        ] {
            assert!(is_blocked_ip(blocked.parse().unwrap()), "{blocked}");
        }
        for public in [
            "93.184.216.34",
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.1",
            "172.32.0.1",
            "2606:4700::1",
            "::ffff:93.184.216.34",
        ] {
            assert!(!is_blocked_ip(public.parse().unwrap()), "{public}");
        }
    }

    #[test]
    fn literal_hosts_are_checked_in_every_spelling() {
        for url in [
            "http://127.0.0.1:8080/x",
            "http://[::1]:8080/x",
            "http://[::ffff:127.0.0.1]/x",
            "http://2130706433/x",
            "http://0x7f.1/x",
            "http://0/x",
            "http://169.254.169.254/latest/meta-data",
            "https://[fd00::1]/manifest.json",
        ] {
            assert!(url_is_blocked(&Url::parse(url).unwrap()), "{url}");
        }
        for url in [
            "https://provider.example.org/x",
            "https://93.184.216.34/x",
            "http://localhost:8080/x",
        ] {
            assert!(!url_is_blocked(&Url::parse(url).unwrap()), "{url}");
        }
    }

    #[tokio::test]
    async fn a_name_that_resolves_inward_is_refused_at_connect_time() {
        let server = wiremock::MockServer::start().await;
        let url = format!("http://localhost:{}/x", server.address().port());
        let client = reqwest::Client::builder()
            .dns_resolver(std::sync::Arc::new(PublicOnlyResolver::new(
                ProxyHosts::default(),
            )))
            .no_proxy()
            .build()
            .unwrap();

        let error = client
            .get(&url)
            .send()
            .await
            .expect_err("localhost must not be reachable");
        assert!(is_blocked_resolution(&error), "{error:?}");
        assert!(server.received_requests().await.unwrap().is_empty());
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

        // The uppercase form of a pair is the one the client reads.
        let both = proxies(&[
            ("HTTP_PROXY", "http://upper:1"),
            ("http_proxy", "http://lower:1"),
        ]);
        assert!(both.contains("upper"));
        assert!(!both.contains("lower"));
    }

    #[tokio::test]
    async fn a_name_is_judged_by_what_it_resolves_to_before_a_proxied_request() {
        assert!(name_resolves_inward("localhost").await);
        assert!(name_resolves_inward_blocking("localhost"));
        // A name this host cannot resolve is left to the proxy.
        assert!(!name_resolves_inward("provider.invalid").await);
        assert!(!name_resolves_inward_blocking("provider.invalid"));

        assert_eq!(
            dns_name(&Url::parse("http://internal-fhir:8000/x").unwrap()),
            Some("internal-fhir")
        );
        assert_eq!(
            dns_name(&Url::parse("http://10.99.0.10:8000/x").unwrap()),
            None
        );
        assert_eq!(dns_name(&Url::parse("http://[::1]/x").unwrap()), None);
    }

    fn addrs(ips: &[&str]) -> Vec<SocketAddr> {
        ips.iter()
            .map(|ip| SocketAddr::new(ip.parse().unwrap(), 0))
            .collect()
    }

    #[test]
    fn ahead_of_a_proxied_request_one_blocked_address_refuses_the_name() {
        for mixed in [
            ["93.184.216.34", "10.0.0.5"],
            ["10.0.0.5", "93.184.216.34"],
            ["2606:4700::1", "::1"],
            ["93.184.216.34", "169.254.169.254"],
            ["93.184.216.34", "::ffff:127.0.0.1"],
        ] {
            assert!(any_blocked(addrs(&mixed)), "{mixed:?}");
        }
        assert!(any_blocked(addrs(&["127.0.0.1", "::1"])));
        assert!(any_blocked(addrs(&["192.168.1.1"])));

        assert!(!any_blocked(addrs(&["93.184.216.34", "2606:4700::1"])));
        assert!(!any_blocked(addrs(&["8.8.8.8"])));
        // A name that resolved to nothing is left to the proxy.
        assert!(!any_blocked(addrs(&[])));
    }

    /// The proxy is reached although its name resolves to loopback, and it is
    /// handed the target name unresolved: what the check ahead of the request
    /// exists for.
    #[tokio::test]
    async fn the_proxy_host_is_resolved_without_the_filter() {
        let proxy = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(200))
            .mount(&proxy)
            .await;
        let proxy_url = format!("http://localhost:{}", proxy.address().port());
        let client = |hosts: ProxyHosts| {
            reqwest::Client::builder()
                .dns_resolver(std::sync::Arc::new(PublicOnlyResolver::new(hosts)))
                .proxy(reqwest::Proxy::all(proxy_url.as_str()).unwrap())
                .build()
                .unwrap()
        };

        let error = client(ProxyHosts::default())
            .get("http://provider.invalid/file.ndjson")
            .send()
            .await
            .expect_err("an unexempted proxy on loopback is not reachable");
        assert!(is_blocked_resolution(&error), "{error:?}");
        assert!(proxy.received_requests().await.unwrap().is_empty());

        let response = client(proxies(&[("HTTP_PROXY", proxy_url.as_str())]))
            .get("http://provider.invalid/file.ndjson")
            .send()
            .await
            .expect("the proxy is reached");
        assert!(response.status().is_success());
        assert_eq!(proxy.received_requests().await.unwrap().len(), 1);
    }
}

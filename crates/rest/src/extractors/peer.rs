//! Peer-address extractor, for attributing a request that has no principal.
//!
//! [`PeerIp`] reads the [`ConnectInfo`] the binary attaches when it serves the
//! app, and yields `None` when there is none — a router driven directly in a
//! test, or a deployment that never asked for it. It is infallible by design:
//! no request should be rejected for lacking an address, only attributed
//! differently.
//!
//! When the connection comes from a proxy the operator listed in
//! `HFS_TRUSTED_PROXIES`, the address is the client that proxy reports in
//! `X-Forwarded-For` instead. The header is read for no other peer, so a
//! client cannot choose the address it is billed to.

use axum::{
    extract::{ConnectInfo, FromRequestParts},
    http::{HeaderMap, request::Parts},
};
use helios_persistence::core::ResourceStorage;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;

use crate::config::ServerConfig;
use crate::rate_limit::RateKeys;
use crate::state::AppState;

const X_FORWARDED_FOR: &str = "x-forwarded-for";

/// The address the request came from, when the server is wired to record it.
///
/// Not an identity, and never an input to authorization. Behind a proxy that
/// is not listed in `HFS_TRUSTED_PROXIES` every request shares the proxy's
/// address. It is the last resort for rate limiting an unauthenticated
/// deployment, where the alternative is one bucket for the whole world.
#[derive(Debug, Clone, Copy)]
pub struct PeerIp(pub Option<IpAddr>);

impl PeerIp {
    /// The address `parts` is attributed to: the TCP peer, or the client a
    /// trusted proxy forwarded the request for.
    fn resolve(parts: &Parts, trusted: &TrustedProxies) -> Self {
        PeerIp(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(addr)| client_addr(addr.ip(), &parts.headers, trusted)),
        )
    }
}

impl<S> FromRequestParts<AppState<S>> for PeerIp
where
    S: ResourceStorage + Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState<S>,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self::resolve(parts, &state.config().trusted_proxies))
    }
}

/// The networks whose hosts are reverse proxies in front of this server
/// (`HFS_TRUSTED_PROXIES`): a comma-separated list of CIDR blocks or single
/// addresses, such as `10.0.0.0/8, 192.0.2.7, fd00::/8`. Empty by default,
/// which trusts no forwarding header from anyone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrustedProxies(Vec<Network>);

impl TrustedProxies {
    /// Whether no proxy is trusted, the default.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether `ip` is one of the trusted proxies. An IPv4-mapped IPv6
    /// address (`::ffff:a.b.c.d`) is matched as its IPv4 address.
    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        self.0.iter().any(|network| network.contains(ip))
    }
}

impl FromStr for TrustedProxies {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(Network::from_str)
            .collect::<Result<Vec<_>, _>>()
            .map(TrustedProxies)
    }
}

/// One CIDR block, held as its network address and prefix length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Network {
    addr: IpAddr,
    prefix: u8,
}

impl Network {
    fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip) {
            (IpAddr::V4(network), IpAddr::V4(ip)) => {
                u32::from(ip) & mask_v4(self.prefix) == u32::from(network)
            }
            (IpAddr::V6(network), IpAddr::V6(ip)) => {
                u128::from(ip) & mask_v6(self.prefix) == u128::from(network)
            }
            _ => false,
        }
    }
}

fn mask_v4(prefix: u8) -> u32 {
    u32::MAX
        .checked_shl(32 - u32::from(prefix.min(32)))
        .unwrap_or(0)
}

fn mask_v6(prefix: u8) -> u128 {
    u128::MAX
        .checked_shl(128 - u32::from(prefix.min(128)))
        .unwrap_or(0)
}

impl FromStr for Network {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (addr, prefix) = match s.split_once('/') {
            Some((addr, prefix)) => (addr, Some(prefix)),
            None => (s, None),
        };
        let addr: IpAddr = addr
            .trim()
            .parse()
            .map_err(|_| format!("`{s}` is not an IP address or CIDR block"))?;
        let max: u8 = match addr {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        let prefix = match prefix {
            Some(prefix) => prefix
                .trim()
                .parse::<u8>()
                .ok()
                .filter(|prefix| *prefix <= max)
                .ok_or_else(|| format!("`{s}`: the prefix length must be 0 to {max}"))?,
            None => max,
        };
        let addr = match addr {
            IpAddr::V4(v4) => IpAddr::V4(Ipv4Addr::from(u32::from(v4) & mask_v4(prefix))),
            IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & mask_v6(prefix))),
        };
        Ok(Network { addr, prefix })
    }
}

/// The address a request from TCP peer `peer` is attributed to.
///
/// Unless `peer` is a trusted proxy this is `peer`, whatever the headers say.
/// For a trusted proxy it is the right-most `X-Forwarded-For` address that is
/// not itself a trusted proxy: each proxy appends the address it received
/// from, so that is the first address not written by the operator's own
/// infrastructure, and everything to its left is whatever the client sent.
/// When every address is a trusted proxy the left-most one is used. A missing
/// header, or an entry that is not an address before an untrusted one is
/// found, leaves the request attributed to `peer`.
pub(crate) fn client_addr(peer: IpAddr, headers: &HeaderMap, trusted: &TrustedProxies) -> IpAddr {
    if !trusted.contains(peer) {
        return peer;
    }
    let mut client = peer;
    for value in headers.get_all(X_FORWARDED_FOR).iter().rev() {
        let Ok(value) = value.to_str() else {
            return peer;
        };
        for entry in value.rsplit(',') {
            let Some(addr) = forwarded_addr(entry) else {
                return peer;
            };
            if !trusted.contains(addr) {
                return addr;
            }
            client = addr;
        }
    }
    client
}

/// One `X-Forwarded-For` entry as an address: `a.b.c.d`, `a.b.c.d:port`,
/// an IPv6 address, `[v6]` or `[v6]:port`.
fn forwarded_addr(entry: &str) -> Option<IpAddr> {
    let entry = entry.trim();
    let addr = if let Ok(addr) = entry.parse::<IpAddr>() {
        addr
    } else if let Ok(addr) = entry.parse::<SocketAddr>() {
        addr.ip()
    } else {
        let bare = entry.strip_prefix('[')?.strip_suffix(']')?;
        IpAddr::V6(bare.parse().ok()?)
    };
    Some(addr.to_canonical())
}

/// Who a per-peer rate limit bills a request without a principal to: the
/// peer's own network and, for an IPv6 peer, the wider network around it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RateLimitPeer {
    network: IpAddr,
    wide: Option<WideNetwork>,
}

/// A network several billed peers share, and the multiple of one peer's limit
/// they have together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WideNetwork {
    addr: IpAddr,
    prefix: u8,
    factor: u32,
}

impl RateLimitPeer {
    /// The keys this peer is charged to on a surface whose keys start with
    /// `scope`.
    pub(crate) fn rate_keys(&self, scope: &str) -> RateKeys {
        RateKeys {
            key: format!("{scope}ip:{}", self.network),
            wide: self.wide.map(|wide| {
                (
                    format!("{scope}net:{}/{}", wide.addr, wide.prefix),
                    wide.factor,
                )
            }),
        }
    }
}

/// The peer `ip` is billed as.
///
/// An IPv6 peer is billed twice: to its own network
/// (`HFS_RATE_LIMIT_IPV6_PREFIX`) at the configured limit, and to the wider
/// network around it (`HFS_RATE_LIMIT_IPV6_WIDE_PREFIX`) at
/// `HFS_RATE_LIMIT_IPV6_WIDE_FACTOR` times that limit, so a client that holds
/// a /56 or a /48 does not get a fresh budget from each /64 in it. There is no
/// wider network when the factor is 0 or the wide prefix is not shorter than
/// the first one. An IPv4 peer is billed per address only.
pub(crate) fn rate_limit_peer(ip: IpAddr, config: &ServerConfig) -> RateLimitPeer {
    let prefix = config.rate_limit_ipv6_wide_prefix;
    let factor = config.rate_limit_ipv6_wide_factor;
    let widens =
        ip.to_canonical().is_ipv6() && factor > 0 && prefix < config.rate_limit_ipv6_prefix;
    RateLimitPeer {
        network: rate_limit_network(ip, config.rate_limit_ipv6_prefix),
        wide: widens.then(|| WideNetwork {
            addr: rate_limit_network(ip, prefix),
            prefix,
            factor,
        }),
    }
}

/// The address a per-peer rate limit bills `ip` to: an IPv4 address itself,
/// and for an IPv6 address the network of its first `ipv6_prefix` bits
/// (`HFS_RATE_LIMIT_IPV6_PREFIX`, default 64).
///
/// An IPv6 client is normally given a /64 at least and can send each request
/// from a new address in it, so billing the full address would hand out a
/// fresh budget per request. An IPv4-mapped IPv6 address (`::ffff:a.b.c.d`)
/// is billed as its IPv4 address, not by a prefix it shares with every other
/// mapped host.
pub(crate) fn rate_limit_network(ip: IpAddr, ipv6_prefix: u8) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => {
            let host_bits = 128 - u32::from(ipv6_prefix.min(128));
            let mask = u128::MAX.checked_shl(host_bits).unwrap_or(0);
            IpAddr::V6(Ipv6Addr::from(u128::from(v6) & mask))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;

    fn proxies(list: &str) -> TrustedProxies {
        list.parse().expect("a valid proxy list")
    }

    fn request(peer: Option<&str>, forwarded: &[&str]) -> Parts {
        let mut builder = Request::builder();
        for value in forwarded {
            builder = builder.header(X_FORWARDED_FOR, *value);
        }
        let mut req = builder.body(()).unwrap();
        if let Some(peer) = peer {
            let addr = SocketAddr::new(peer.parse().unwrap(), 54321);
            req.extensions_mut().insert(ConnectInfo(addr));
        }
        req.into_parts().0
    }

    fn resolved(peer: &str, forwarded: &[&str], trusted: &str) -> IpAddr {
        PeerIp::resolve(&request(Some(peer), forwarded), &proxies(trusted))
            .0
            .expect("a peer was recorded")
    }

    fn ip(addr: &str) -> IpAddr {
        addr.parse().unwrap()
    }

    #[test]
    fn yields_none_when_the_server_records_no_peer() {
        let parts = request(None, &["198.51.100.1"]);
        assert!(PeerIp::resolve(&parts, &proxies("")).0.is_none());
        assert!(PeerIp::resolve(&parts, &proxies("0.0.0.0/0")).0.is_none());
    }

    #[test]
    fn reads_the_address_from_connect_info() {
        assert_eq!(resolved("203.0.113.7", &[], ""), ip("203.0.113.7"));
    }

    #[test]
    fn no_forwarding_header_is_read_when_no_proxy_is_trusted() {
        assert!(TrustedProxies::default().is_empty());
        assert_eq!(proxies(""), TrustedProxies::default());
        assert_eq!(resolved("10.0.0.1", &["198.51.100.1"], ""), ip("10.0.0.1"));
    }

    #[test]
    fn an_untrusted_peer_cannot_name_its_own_address() {
        assert_eq!(
            resolved("203.0.113.7", &["198.51.100.1"], "10.0.0.0/8"),
            ip("203.0.113.7")
        );
    }

    #[test]
    fn a_trusted_proxy_reports_the_client() {
        assert_eq!(
            resolved("10.0.0.1", &["198.51.100.1"], "10.0.0.0/8"),
            ip("198.51.100.1")
        );
    }

    #[test]
    fn the_right_most_untrusted_address_is_the_client() {
        assert_eq!(
            resolved(
                "10.0.0.1",
                &["198.51.100.1, 10.0.0.3, 192.0.2.7"],
                "10.0.0.0/8, 192.0.2.7"
            ),
            ip("198.51.100.1")
        );
    }

    #[test]
    fn a_left_most_address_the_client_wrote_is_not_used() {
        assert_eq!(
            resolved(
                "10.0.0.1",
                &["192.0.2.99, 198.51.100.1, 10.0.0.3"],
                "10.0.0.0/8"
            ),
            ip("198.51.100.1")
        );
        assert_eq!(
            resolved("10.0.0.1", &["not-an-address, 198.51.100.1"], "10.0.0.0/8"),
            ip("198.51.100.1")
        );
    }

    #[test]
    fn repeated_headers_are_read_as_one_list() {
        assert_eq!(
            resolved(
                "10.0.0.1",
                &["192.0.2.99", "198.51.100.1", "10.0.0.3"],
                "10.0.0.0/8"
            ),
            ip("198.51.100.1")
        );
    }

    #[test]
    fn a_missing_or_malformed_header_falls_back_to_the_peer() {
        assert_eq!(resolved("10.0.0.1", &[], "10.0.0.0/8"), ip("10.0.0.1"));
        assert_eq!(resolved("10.0.0.1", &[""], "10.0.0.0/8"), ip("10.0.0.1"));
        assert_eq!(
            resolved("10.0.0.1", &["198.51.100.1, unknown"], "10.0.0.0/8"),
            ip("10.0.0.1")
        );
        assert_eq!(
            resolved("10.0.0.1", &["198.51.100.1, , 10.0.0.3"], "10.0.0.0/8"),
            ip("10.0.0.1")
        );
    }

    #[test]
    fn a_chain_of_only_trusted_proxies_resolves_to_the_farthest() {
        assert_eq!(
            resolved("10.0.0.1", &["10.0.0.9, 10.0.0.3"], "10.0.0.0/8"),
            ip("10.0.0.9")
        );
    }

    #[test]
    fn forwarded_entries_may_carry_ports_and_brackets() {
        let trusted = "10.0.0.0/8";
        assert_eq!(
            resolved("10.0.0.1", &["198.51.100.1:4711"], trusted),
            ip("198.51.100.1")
        );
        assert_eq!(
            resolved("10.0.0.1", &["2001:db8::7"], trusted),
            ip("2001:db8::7")
        );
        assert_eq!(
            resolved("10.0.0.1", &["[2001:db8::7]"], trusted),
            ip("2001:db8::7")
        );
        assert_eq!(
            resolved("10.0.0.1", &["[2001:db8::7]:4711"], trusted),
            ip("2001:db8::7")
        );
    }

    #[test]
    fn mapped_ipv4_addresses_match_ipv4_networks() {
        assert_eq!(
            resolved("::ffff:10.0.0.1", &["198.51.100.1"], "10.0.0.0/8"),
            ip("198.51.100.1")
        );
        assert_eq!(
            resolved("10.0.0.1", &["198.51.100.1, ::ffff:10.0.0.3"], "10.0.0.0/8"),
            ip("198.51.100.1")
        );
    }

    #[test]
    fn networks_match_by_prefix() {
        let trusted = proxies("10.1.0.0/16, 192.0.2.7, fd00::/8, 2001:db8::1");
        for inside in [
            "10.1.0.0",
            "10.1.255.255",
            "192.0.2.7",
            "fd12::1",
            "2001:db8::1",
        ] {
            assert!(trusted.contains(ip(inside)), "{inside}");
        }
        for outside in [
            "10.2.0.0",
            "10.0.255.255",
            "192.0.2.8",
            "fe80::1",
            "2001:db8::2",
        ] {
            assert!(!trusted.contains(ip(outside)), "{outside}");
        }
        assert!(proxies("0.0.0.0/0").contains(ip("203.0.113.7")));
        assert!(!proxies("0.0.0.0/0").contains(ip("2001:db8::1")));
        assert!(proxies("::/0").contains(ip("2001:db8::1")));
        assert!(proxies("10.1.2.3/16").contains(ip("10.1.200.200")));
    }

    #[test]
    fn the_list_tolerates_spaces_and_empty_entries() {
        assert_eq!(
            proxies(" 10.0.0.0/8 ,, 192.0.2.7 ,"),
            proxies("10.0.0.0/8,192.0.2.7")
        );
        assert!(proxies(" , ").is_empty());
    }

    #[test]
    fn a_malformed_network_is_refused() {
        for bad in [
            "10.0.0.0/33",
            "fd00::/129",
            "10.0.0.0/",
            "10.0.0/8",
            "proxy.internal",
            "10.0.0.0/-1",
        ] {
            assert!(bad.parse::<TrustedProxies>().is_err(), "{bad}");
        }
    }

    fn billed(ip: &str, prefix: u8) -> IpAddr {
        rate_limit_network(ip.parse().unwrap(), prefix)
    }

    fn keys(ip: &str, prefix: u8, wide_prefix: u8, wide_factor: u32) -> RateKeys {
        let config = ServerConfig {
            rate_limit_ipv6_prefix: prefix,
            rate_limit_ipv6_wide_prefix: wide_prefix,
            rate_limit_ipv6_wide_factor: wide_factor,
            ..ServerConfig::for_testing()
        };
        rate_limit_peer(ip.parse().unwrap(), &config).rate_keys("t|")
    }

    #[test]
    fn an_ipv6_peer_is_billed_to_its_network_and_the_wider_one() {
        assert_eq!(
            keys("2001:db8:1:2::9", 64, 48, 16),
            RateKeys {
                key: "t|ip:2001:db8:1:2::".to_string(),
                wide: Some(("t|net:2001:db8:1::/48".to_string(), 16)),
            }
        );
        assert_eq!(
            keys("2001:db8:1:2::9", 64, 48, 16).wide,
            keys("2001:db8:1:ffff::1", 64, 48, 16).wide
        );
        assert_ne!(
            keys("2001:db8:1:2::9", 64, 48, 16).wide,
            keys("2001:db8:2:2::9", 64, 48, 16).wide
        );
    }

    #[test]
    fn ipv4_peers_have_no_wider_network() {
        assert_eq!(
            keys("203.0.113.7", 64, 48, 16),
            RateKeys::single("t|ip:203.0.113.7".to_string())
        );
        assert_eq!(
            keys("::ffff:203.0.113.7", 64, 48, 16),
            RateKeys::single("t|ip:203.0.113.7".to_string())
        );
    }

    #[test]
    fn the_wider_network_can_be_turned_off() {
        assert!(keys("2001:db8:1:2::9", 64, 48, 0).wide.is_none());
        assert!(keys("2001:db8:1:2::9", 48, 48, 16).wide.is_none());
        assert!(keys("2001:db8:1:2::9", 48, 64, 16).wide.is_none());
    }

    #[test]
    fn ipv6_peers_in_one_prefix_share_a_bucket() {
        assert_eq!(
            billed("2001:db8:1:2::1", 64),
            billed("2001:db8:1:2:ffff::9", 64)
        );
        assert_eq!(
            billed("2001:db8:1:2:aaaa:bbbb:cccc:dddd", 64),
            "2001:db8:1:2::".parse::<IpAddr>().unwrap()
        );
        assert_ne!(billed("2001:db8:1:2::1", 64), billed("2001:db8:1:3::1", 64));
    }

    #[test]
    fn the_ipv6_prefix_sets_how_wide_a_bucket_is() {
        assert_eq!(
            billed("2001:db8:1:2::1", 48),
            billed("2001:db8:1:ff::1", 48)
        );
        assert_ne!(billed("2001:db8:1:2::1", 48), billed("2001:db8:2:2::1", 48));
        assert_ne!(billed("2001:db8::1", 128), billed("2001:db8::2", 128));
        assert_eq!(billed("2001:db8::1", 0), billed("fe80::1", 0));
    }

    #[test]
    fn ipv4_peers_and_mapped_ipv4_peers_are_billed_per_address() {
        let v4: IpAddr = "203.0.113.7".parse().unwrap();
        assert_eq!(billed("203.0.113.7", 64), v4);
        assert_eq!(billed("::ffff:203.0.113.7", 64), v4);
        assert_ne!(
            billed("::ffff:203.0.113.7", 64),
            billed("::ffff:203.0.113.8", 64)
        );
    }
}

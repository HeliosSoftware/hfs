//! Which addresses a request to a caller-chosen destination must not reach.
//!
//! Subscription deliveries, `$bulk-submit` fetches and SQL-on-FHIR remote
//! `resolve()` all connect to hosts named by a caller. Each has its own switch
//! and its own way of applying the rule; the rule itself is
//! [`is_blocked_address`].
//!
//! Lives here, at the bottom of the dependency graph, so every crate that
//! makes such a request can call it.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Whether `ip` is refused as the target of a request to a caller-chosen
/// destination.
///
/// Always refused:
///
/// - IPv4: `0.0.0.0/8`, loopback, link-local (cloud instance metadata
///   included), shared `100.64.0.0/10`, `192.0.0.0/24`, documentation,
///   benchmarking `198.18.0.0/15`, multicast, and `240.0.0.0/4` with the
///   broadcast address.
/// - IPv6: unspecified, loopback, link-local, multicast, and the local-use
///   NAT64 prefix `64:ff9b:1::/48`, whose embedded IPv4 address has no fixed
///   position.
///
/// Refused unless `allow_private`: RFC 1918 and IPv6 unique local `fc00::/7`.
///
/// An IPv6 address that carries an IPv4 address (IPv4-mapped, IPv4-compatible,
/// NAT64 `64:ff9b::/96`, 6to4, Teredo) is refused when that IPv4 address is.
pub fn is_blocked_address(ip: IpAddr, allow_private: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4, allow_private),
        IpAddr::V6(v6) => is_blocked_v6(v6, allow_private),
    }
}

fn is_blocked_v4(ip: Ipv4Addr, allow_private: bool) -> bool {
    let [a, b, c, _] = ip.octets();
    // "This network", RFC 791: Linux connects 0.0.0.0 to the local host.
    let this_network = a == 0;
    // Shared address space, RFC 6598: carrier NAT and cloud-internal services.
    let shared = a == 100 && (b & 0xc0) == 64;
    // IETF protocol assignments, RFC 6890.
    let protocol_assignments = (a, b, c) == (192, 0, 0);
    // Benchmarking, RFC 2544.
    let benchmarking = a == 198 && (b & 0xfe) == 18;
    // Reserved, RFC 1112, and the broadcast address.
    let reserved = a >= 240;
    this_network
        || ip.is_loopback()
        || ip.is_link_local()
        || shared
        || protocol_assignments
        || ip.is_documentation()
        || benchmarking
        || ip.is_multicast()
        || reserved
        || (!allow_private && ip.is_private())
}

fn is_blocked_v6(ip: Ipv6Addr, allow_private: bool) -> bool {
    let segments = ip.segments();
    let link_local = (segments[0] & 0xffc0) == 0xfe80;
    let unique_local = (segments[0] & 0xfe00) == 0xfc00;
    let local_use_nat64 = segments[..3] == [0x64, 0xff9b, 1];
    ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || link_local
        || local_use_nat64
        || (!allow_private && unique_local)
        || embedded_ipv4(ip)
            .into_iter()
            .flatten()
            .any(|v4| is_blocked_v4(v4, allow_private))
}

/// The IPv4 addresses `ip` carries: one for the mapped, compatible, NAT64 and
/// 6to4 forms, the server's and the client's for Teredo, none otherwise.
fn embedded_ipv4(ip: Ipv6Addr) -> [Option<Ipv4Addr>; 2] {
    let v4 = |high: u16, low: u16| Ipv4Addr::from((u32::from(high) << 16) | u32::from(low));
    match ip.segments() {
        // IPv4-compatible `::/96`, IPv4-mapped `::ffff:0:0/96` and NAT64
        // `64:ff9b::/96`: the last 32 bits.
        [0, 0, 0, 0, 0, 0 | 0xffff, high, low] | [0x64, 0xff9b, 0, 0, 0, 0, high, low] => {
            [Some(v4(high, low)), None]
        }
        // 6to4: the 32 bits after the prefix.
        [0x2002, high, low, ..] => [Some(v4(high, low)), None],
        // Teredo: the server after the prefix, the client inverted at the end.
        [0x2001, 0, high, low, _, _, client_high, client_low] => {
            [Some(v4(high, low)), Some(v4(!client_high, !client_low))]
        }
        _ => [None, None],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// IPv4 addresses refused whatever `allow_private` is: the first and last
    /// of each range, and well-known members.
    const ALWAYS_BLOCKED_V4: &[&str] = &[
        "0.0.0.0",
        "0.255.255.255",
        "100.64.0.0",
        "100.100.100.200",
        "100.127.255.255",
        "127.0.0.0",
        "127.0.0.1",
        "127.255.255.255",
        "169.254.0.0",
        "169.254.169.254",
        "169.254.255.255",
        "192.0.0.0",
        "192.0.0.255",
        "192.0.2.0",
        "192.0.2.255",
        "198.18.0.0",
        "198.19.255.255",
        "198.51.100.0",
        "198.51.100.255",
        "203.0.113.0",
        "203.0.113.255",
        "224.0.0.0",
        "239.255.255.255",
        "240.0.0.0",
        "255.255.255.254",
        "255.255.255.255",
    ];

    /// IPv4 addresses refused unless `allow_private`.
    const PRIVATE_V4: &[&str] = &[
        "10.0.0.0",
        "10.255.255.255",
        "172.16.0.0",
        "172.31.255.255",
        "192.168.0.0",
        "192.168.255.255",
    ];

    /// IPv4 addresses that are never refused: the neighbours of each range.
    const PUBLIC_V4: &[&str] = &[
        "1.0.0.0",
        "1.1.1.1",
        "8.8.8.8",
        "9.255.255.255",
        "11.0.0.0",
        "93.184.216.34",
        "100.63.255.255",
        "100.128.0.0",
        "126.255.255.255",
        "128.0.0.0",
        "169.253.255.255",
        "169.255.0.0",
        "172.15.255.255",
        "172.32.0.0",
        "192.0.1.0",
        "192.0.1.255",
        "192.0.3.0",
        "192.167.255.255",
        "192.169.0.0",
        "198.17.255.255",
        "198.20.0.0",
        "198.51.99.255",
        "198.51.101.0",
        "203.0.112.255",
        "203.0.114.0",
        "223.255.255.255",
    ];

    fn v4(address: &str) -> Ipv4Addr {
        address.parse().unwrap()
    }

    fn v6(address: &str) -> Ipv6Addr {
        address.parse().unwrap()
    }

    /// `ip` itself and every IPv6 form that carries it.
    fn forms(ip: Ipv4Addr) -> Vec<IpAddr> {
        let [a, b, c, d] = ip.octets();
        let high = u16::from_be_bytes([a, b]);
        let low = u16::from_be_bytes([c, d]);
        let public = v4("93.184.216.34").octets();
        let public_high = u16::from_be_bytes([public[0], public[1]]);
        let public_low = u16::from_be_bytes([public[2], public[3]]);
        [
            // IPv4-mapped.
            [0, 0, 0, 0, 0, 0xffff, high, low],
            // IPv4-compatible.
            [0, 0, 0, 0, 0, 0, high, low],
            // NAT64.
            [0x64, 0xff9b, 0, 0, 0, 0, high, low],
            // 6to4, with a subnet and an interface identifier.
            [0x2002, high, low, 0, 0, 0, 0, 1],
            [0x2002, high, low, 0xabcd, 1, 2, 3, 4],
            // Teredo, as the server and as the client.
            [0x2001, 0, high, low, 0, 0xffff, !public_high, !public_low],
            [0x2001, 0, public_high, public_low, 0, 0xffff, !high, !low],
        ]
        .into_iter()
        .map(|segments| IpAddr::V6(Ipv6Addr::from(segments)))
        .chain([IpAddr::V4(ip)])
        .collect()
    }

    #[test]
    fn always_blocked_ipv4_is_refused_in_every_form() {
        for address in ALWAYS_BLOCKED_V4 {
            for ip in forms(v4(address)) {
                assert!(is_blocked_address(ip, false), "{address} as {ip}");
                assert!(is_blocked_address(ip, true), "{address} as {ip}");
            }
        }
    }

    #[test]
    fn private_ipv4_is_refused_in_every_form_unless_allowed() {
        for address in PRIVATE_V4 {
            for ip in forms(v4(address)) {
                assert!(is_blocked_address(ip, false), "{address} as {ip}");
                assert!(!is_blocked_address(ip, true), "{address} as {ip}");
            }
        }
    }

    #[test]
    fn public_ipv4_is_reachable_in_every_form() {
        for address in PUBLIC_V4 {
            for ip in forms(v4(address)) {
                assert!(!is_blocked_address(ip, false), "{address} as {ip}");
                assert!(!is_blocked_address(ip, true), "{address} as {ip}");
            }
        }
    }

    #[test]
    fn ipv6_ranges() {
        for address in [
            "::",
            "::1",
            "fe80::",
            "fe80::1",
            "febf:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            "ff00::",
            "ff02::1",
            "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            // Local-use NAT64, whatever the bits after the prefix spell.
            "64:ff9b:1::",
            "64:ff9b:1::8.8.8.8",
            "64:ff9b:1:ffff:ffff:ffff:ffff:ffff",
        ] {
            let ip = IpAddr::V6(v6(address));
            assert!(is_blocked_address(ip, false), "{address}");
            assert!(is_blocked_address(ip, true), "{address}");
        }
        for address in [
            "fc00::",
            "fd00:ec2::254",
            "fd12:3456::1",
            "fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        ] {
            let ip = IpAddr::V6(v6(address));
            assert!(is_blocked_address(ip, false), "{address}");
            assert!(!is_blocked_address(ip, true), "{address}");
        }
        for address in [
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            // Neighbours of the prefixes above.
            "2001:1::1",
            "2003::1",
            "64:ff9a:ffff:ffff:ffff:ffff:ffff:ffff",
            "64:ff9b:0:0:0:1:a00:1",
            "64:ff9b:2::",
        ] {
            let ip = IpAddr::V6(v6(address));
            assert!(!is_blocked_address(ip, false), "{address}");
            assert!(!is_blocked_address(ip, true), "{address}");
        }
    }
}

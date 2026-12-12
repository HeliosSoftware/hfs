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
/// - IPv6: unspecified, loopback, link-local, multicast, the local-use NAT64
///   prefix `64:ff9b:1::/48`, whose embedded IPv4 address has no fixed
///   position, discard-only `100::/64`, benchmarking `2001:2::/48`, the
///   non-routable identifiers `2001:10::/28`, `2001:20::/28` and
///   `2001:30::/28`, documentation `2001:db8::/32` and `3fff::/20`, SRv6
///   SIDs `5f00::/16`, and every other address outside global unicast
///   `2000::/3` (unallocated and reserved space, #3817) except the two
///   private ranges and the four IPv4-carrying forms below.
///
/// Refused unless `allow_private`: RFC 1918, IPv6 unique local `fc00::/7` and
/// the deprecated IPv6 site-local `fec0::/10`.
///
/// An IPv6 address that carries an IPv4 address (IPv4-mapped, IPv4-compatible,
/// IPv4-translated `::ffff:0:0:0/96`, NAT64 `64:ff9b::/96`, 6to4, Teredo, or an
/// ISATAP interface identifier under any prefix) is refused when that IPv4
/// address is. Outside `2000::/3` only the mapped, compatible, translated and
/// NAT64 forms are reachable at all, each when its IPv4 address is.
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
    // Site-local, deprecated by RFC 3879: the private addressing of older
    // networks.
    let site_local = (segments[0] & 0xffc0) == 0xfec0;
    let local_use_nat64 = segments[..3] == [0x64, 0xff9b, 1];
    // Discard-only, RFC 6666.
    let discard = segments[..4] == [0x100, 0, 0, 0];
    // Benchmarking, RFC 5180.
    let benchmarking = segments[..3] == [0x2001, 2, 0];
    // ORCHID `2001:10::/28` (RFC 4843), ORCHIDv2 `2001:20::/28` (RFC 7343)
    // and DRIP `2001:30::/28` (RFC 9374): identifiers, not routable.
    let identifiers = segments[0] == 0x2001 && matches!(segments[1] & 0xfff0, 0x10 | 0x20 | 0x30);
    // Documentation, RFC 3849 and RFC 9637.
    let documentation = (segments[0] == 0x2001 && segments[1] == 0xdb8)
        || (segments[0] == 0x3fff && (segments[1] & 0xf000) == 0);
    // SRv6 SIDs, RFC 9602.
    let srv6_sids = segments[0] == 0x5f00;
    // IANA allocates global unicast from `2000::/3` only. Outside it, an
    // address is public only in a form judged by the IPv4 address it carries:
    // IPv4-compatible, IPv4-mapped, IPv4-translated or NAT64 `64:ff9b::/96`.
    // The private ranges follow `allow_private` below. The rest is unallocated
    // or reserved, and is refused whatever `allow_private` is, like the other
    // ranges that are never public.
    let global_unicast = (segments[0] & 0xe000) == 0x2000;
    let judged_by_ipv4 = matches!(
        segments,
        [0, 0, 0, 0, 0, 0 | 0xffff, _, _]
            | [0, 0, 0, 0, 0xffff, 0, _, _]
            | [0x64, 0xff9b, 0, 0, 0, 0, _, _]
    );
    let unallocated = !(global_unicast || unique_local || site_local || judged_by_ipv4);
    ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || link_local
        || local_use_nat64
        || discard
        || benchmarking
        || identifiers
        || documentation
        || srv6_sids
        || unallocated
        || (!allow_private && (unique_local || site_local))
        || embedded_ipv4(ip)
            .into_iter()
            .flatten()
            .any(|v4| is_blocked_v4(v4, allow_private))
}

/// The IPv4 addresses `ip` carries. Its prefix gives one for the mapped,
/// compatible, translated, NAT64 and 6to4 forms, and the server's and the
/// client's for Teredo. An ISATAP interface identifier gives one more, under
/// any prefix.
fn embedded_ipv4(ip: Ipv6Addr) -> [Option<Ipv4Addr>; 3] {
    let v4 = |high: u16, low: u16| Ipv4Addr::from((u32::from(high) << 16) | u32::from(low));
    let segments = ip.segments();
    let [first, second] = match segments {
        // IPv4-compatible `::/96`, IPv4-mapped `::ffff:0:0/96`, IPv4-translated
        // `::ffff:0:0:0/96` (RFC 7915) and NAT64 `64:ff9b::/96`: the last 32
        // bits.
        [0, 0, 0, 0, 0, 0 | 0xffff, high, low]
        | [0, 0, 0, 0, 0xffff, 0, high, low]
        | [0x64, 0xff9b, 0, 0, 0, 0, high, low] => [Some(v4(high, low)), None],
        // 6to4: the 32 bits after the prefix.
        [0x2002, high, low, ..] => [Some(v4(high, low)), None],
        // Teredo: the server after the prefix, the client inverted at the end.
        [0x2001, 0, high, low, _, _, client_high, client_low] => {
            [Some(v4(high, low)), Some(v4(!client_high, !client_low))]
        }
        _ => [None, None],
    };
    // ISATAP, RFC 5214: the interface identifier is `0000:5efe` or `0200:5efe`
    // (an IANA OUI) followed by the IPv4 address, whatever the /64 prefix.
    let isatap = match segments {
        [_, _, _, _, 0 | 0x200, 0x5efe, high, low] => Some(v4(high, low)),
        _ => None,
    };
    [first, second, isatap]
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
            // IPv4-translated.
            [0, 0, 0, 0, 0xffff, 0, high, low],
            // NAT64.
            [0x64, 0xff9b, 0, 0, 0, 0, high, low],
            // ISATAP under a global prefix, with the universal bit clear and
            // set.
            [0x2606, 0x4700, 0, 1, 0, 0x5efe, high, low],
            [0x2606, 0x4700, 0, 1, 0x200, 0x5efe, high, low],
            // ISATAP under a 6to4 prefix that carries a public address.
            [0x2002, public_high, public_low, 0, 0, 0x5efe, high, low],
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
            // Discard-only.
            "100::",
            "100::ffff:ffff:ffff:ffff",
            // Benchmarking.
            "2001:2::",
            "2001:2:0:ffff:ffff:ffff:ffff:ffff",
            // ORCHID, ORCHIDv2 and DRIP.
            "2001:10::",
            "2001:1f:ffff:ffff:ffff:ffff:ffff:ffff",
            "2001:20::",
            "2001:2f:ffff:ffff:ffff:ffff:ffff:ffff",
            "2001:30::",
            "2001:3f:ffff:ffff:ffff:ffff:ffff:ffff",
            // Documentation.
            "2001:db8::",
            "2001:db8::1",
            "2001:db8:ffff:ffff:ffff:ffff:ffff:ffff",
            "3fff::",
            "3fff:fff:ffff:ffff:ffff:ffff:ffff:ffff",
            // SRv6 SIDs.
            "5f00::",
            "5f00:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            // The neighbours of global unicast `2000::/3`.
            "1fff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            "4000::",
            // Unallocated and reserved space outside `2000::/3`: formerly
            // NSAP-mapped `200::/7`, then the unallocated blocks in order.
            "200::1",
            "3ff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            "400::1",
            "800::1",
            "1000::1",
            "4000::1",
            "5eff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            "5f01::",
            "6000::1",
            "8000::1",
            "a000::1",
            "c000::1",
            "e000::1",
            "fbff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            "fe00::",
            "fe7f:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            // `100::/8` outside discard-only `100::/64`.
            "100:0:0:1::",
            "100::1:0:0:0:1",
            "1ff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            // `::/8` outside the forms that carry an IPv4 address, whatever
            // the last 32 bits spell.
            "::1:0:0",
            "::1:8.8.8.8",
            "::fffe:0:127.0.0.1",
            "::ffff:1:127.0.0.1",
            "::ffff:1:8.8.8.8",
            "::1:ffff:0:127.0.0.1",
            "0:0:0:1::",
            "1::",
            "64:ff9a:ffff:ffff:ffff:ffff:ffff:ffff",
            "64:ff9b:0:0:0:1:a00:1",
            "64:ff9b::1:8.8.8.8",
            "64:ff9b:2::",
            "ff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            // An ISATAP interface identifier with a public address under an
            // unallocated prefix.
            "4000::5efe:8.8.8.8",
            // NAT64 carrying loopback and link-local addresses.
            "64:ff9b::127.0.0.1",
            "64:ff9b::169.254.169.254",
            // IPv4-translated and ISATAP carrying loopback, link-local and
            // "this network" addresses.
            "::ffff:0:127.0.0.1",
            "::ffff:0:169.254.169.254",
            "::ffff:0:0.0.0.0",
            "2606:4700::5efe:127.0.0.1",
            "2606:4700::200:5efe:127.0.0.1",
            "2606:4700::5efe:169.254.169.254",
            "fd00::5efe:127.0.0.1",
            "fec0::5efe:127.0.0.1",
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
            // Site-local; link-local below it and multicast above it are
            // refused either way.
            "fec0::",
            "fec0::1",
            "feff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            // NAT64 carrying a private address.
            "64:ff9b::10.0.0.1",
            "64:ff9b::192.168.1.1",
            // IPv4-translated and ISATAP carrying a private address.
            "::ffff:0:10.0.0.1",
            "::ffff:0:192.168.1.1",
            "2606:4700::5efe:10.0.0.1",
            "2606:4700::200:5efe:172.16.0.1",
            // A unique local or site-local prefix with a public address in an
            // ISATAP interface identifier.
            "fd00::5efe:8.8.8.8",
            "fec0::200:5efe:8.8.8.8",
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
            // The first and last address of global unicast `2000::/3`.
            "2000::",
            "3fff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            // NAT64 carrying a public address.
            "64:ff9b::8.8.8.8",
            "64:ff9b::93.184.216.34",
            "2001:1:ffff:ffff:ffff:ffff:ffff:ffff",
            "2001:2:1::",
            "2001:f:ffff:ffff:ffff:ffff:ffff:ffff",
            "2001:40::",
            "2001:db7:ffff:ffff:ffff:ffff:ffff:ffff",
            "2001:db9::",
            "3ffe:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            "3fff:1000::",
            // IPv4-translated and ISATAP carrying a public address.
            "::ffff:0:8.8.8.8",
            "2606:4700::5efe:8.8.8.8",
            "2606:4700::200:5efe:93.184.216.34",
            // Near the ISATAP identifier, with a loopback address in the last
            // 32 bits.
            "2606:4700::100:5efe:127.0.0.1",
            "2606:4700::5efd:127.0.0.1",
            "2606:4700::5eff:127.0.0.1",
            "2606:4700::5efe:0:127.0.0.1",
        ] {
            let ip = IpAddr::V6(v6(address));
            assert!(!is_blocked_address(ip, false), "{address}");
            assert!(!is_blocked_address(ip, true), "{address}");
        }
    }
}

//! Startup warning for a server that authenticates no caller and is bound to an
//! address other hosts can reach.

use std::net::IpAddr;

/// Whether a listener on `ip` can be reached only from this host.
fn is_local_only(ip: IpAddr) -> bool {
    ip.to_canonical().is_loopback()
}

/// Logs one `warn` line when a server that authenticates no caller is bound to
/// an address that is not loopback (`0.0.0.0` and `::` included).
///
/// `reach` says what such a caller can do, and completes the sentence "any peer
/// that can reach it can ...". Returns whether the line was logged.
pub fn warn_if_exposed(service: &str, ip: IpAddr, reach: &str) -> bool {
    if is_local_only(ip) {
        return false;
    }
    tracing::warn!(
        address = %ip,
        "{service} authenticates no caller and listens beyond loopback: any peer that can reach it can {reach}. Use a private network or an authenticating proxy, unless it is meant to be open"
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().expect("address")
    }

    #[test]
    fn loopback_addresses_are_not_warned_about() {
        for text in ["127.0.0.1", "127.8.8.8", "::1", "::ffff:127.0.0.1"] {
            assert!(!warn_if_exposed("svc", ip(text), "read"), "{text}");
        }
    }

    #[test]
    fn every_other_address_is_warned_about() {
        for text in [
            "0.0.0.0",
            "::",
            "10.0.0.5",
            "203.0.113.7",
            "fd00::1",
            "::ffff:10.0.0.5",
        ] {
            assert!(warn_if_exposed("svc", ip(text), "read"), "{text}");
        }
    }
}

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

// Strictly RFC 1918, loopback, and link-local (excludes CGNAT 100.64.0.0/10 per RUST_QUALITY R6.3).
fn is_private_v4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 10
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || a == 127
        || (a == 169 && b == 254)
}

pub fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_private_v4(mapped);
            }
            if v6.is_loopback() {
                return true;
            }
            let seg0 = v6.segments()[0];
            (seg0 & 0xffc0) == 0xfe80 || (seg0 & 0xfe00) == 0xfc00
        }
    }
}

/// Normalizes IPv4-mapped IPv6 addresses to plain IPv4.
pub fn plain_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    }
}

/// Trusts the rightmost `X-Forwarded-For` entry only when `trust_proxy` is true and the direct
/// TCP peer is private. If present and unparseable, returns `None` (never falls back to proxy IP).
pub fn client_ip(peer: IpAddr, forwarded_for: Option<&str>, trust_proxy: bool) -> Option<IpAddr> {
    let direct = plain_ip(peer);
    if !trust_proxy || !is_private_ip(direct) {
        return Some(direct);
    }
    let Some(xff) = forwarded_for.map(str::trim).filter(|s| !s.is_empty()) else {
        return Some(direct);
    };
    let last = xff.rsplit(',').next().map(str::trim).unwrap_or("");
    let bare = last.split('%').next().unwrap_or("");
    bare.parse::<IpAddr>().ok().map(plain_ip)
}

/// Collapses IPv6 addresses to `/64` prefixes for rate-limit fairness.
pub fn network_of(ip: Option<IpAddr>) -> String {
    let Some(ip) = ip.map(plain_ip) else {
        return String::new();
    };
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
        }
    }
}

pub fn is_lan_v4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168)
}

pub fn is_ipv6_loopback_or_ula(v6: Ipv6Addr) -> bool {
    v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn private_and_client_ip_checks() {
        let loop4: IpAddr = "127.0.0.1".parse().unwrap();
        let pub1: IpAddr = "203.0.113.5".parse().unwrap();
        let lan: IpAddr = "192.168.1.50".parse().unwrap();
        let cgnat: IpAddr = "100.64.0.1".parse().unwrap();
        assert!(is_private_ip(loop4));
        assert!(is_private_ip(lan));
        assert!(!is_private_ip(cgnat));
        assert!(!is_private_ip(pub1));
        assert!(is_private_ip("::ffff:192.168.1.1".parse().unwrap()));
        assert!(is_private_ip("fe80::1".parse().unwrap()));
        assert!(is_private_ip("fd12::1".parse().unwrap()));

        assert_eq!(
            client_ip(loop4, Some("1.2.3.4, 203.0.113.5"), true),
            Some(pub1)
        );
        assert_eq!(client_ip(loop4, Some("203.0.113.5"), false), Some(loop4));
        assert_eq!(client_ip(lan, Some("192.168.1.10"), false), Some(lan));
        assert_eq!(client_ip(cgnat, Some("192.168.1.10"), true), Some(cgnat));
        assert_eq!(client_ip(pub1, Some("192.168.1.10"), true), Some(pub1));
        assert_eq!(client_ip(loop4, Some("not-an-ip"), true), None);
        assert_eq!(
            network_of(Some("2001:0db8:0001:0002::99".parse().unwrap())),
            "2001:db8:1:2::/64"
        );
    }
}

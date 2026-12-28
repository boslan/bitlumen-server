use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use url::{Host, Url};

use super::NetGuardError;

const DNS_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn is_private_lan_v4(v4: std::net::Ipv4Addr) -> bool {
    v4.is_private()
}

pub(crate) fn normalize_v4_mapped(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    }
}

pub(crate) fn v6_prefix_groups(v6: Ipv6Addr, groups: usize) -> Ipv6Addr {
    let mut s = v6.segments();
    for seg in s.iter_mut().skip(groups) {
        *seg = 0;
    }
    Ipv6Addr::from(s)
}

/// True when `peer` is localhost, RFC1918, IPv4 link-local, ULA/link-local IPv6, or shares `/64`
/// with `local_server_ip`. Explicitly excludes unspecified (`0.0.0.0`, `::`) and `100.64.0.0/10`.
pub(crate) fn is_local_client_ip(peer: IpAddr, local_server_ip: Option<IpAddr>) -> bool {
    match normalize_v4_mapped(peer) {
        IpAddr::V4(v4) => v4.is_loopback() || is_private_lan_v4(v4) || v4.is_link_local(),
        IpAddr::V6(v6) => {
            if v6.is_unspecified() || v6.is_multicast() {
                return false;
            }
            if v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local() {
                return true;
            }
            match local_server_ip.map(normalize_v4_mapped) {
                Some(IpAddr::V6(local_v6)) if !local_v6.is_unspecified() => {
                    v6_prefix_groups(v6, 4) == v6_prefix_groups(local_v6, 4)
                }
                _ => false,
            }
        }
    }
}

pub(crate) fn is_non_global_ip(ip: IpAddr) -> bool {
    is_blocked_ip(ip, false)
}

pub(super) fn is_blocked_ip(ip: IpAddr, allow_private_loopback: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4, allow_private_loopback),
        IpAddr::V6(v6) => is_blocked_v6(v6, allow_private_loopback),
    }
}

fn is_blocked_v4(v4: std::net::Ipv4Addr, allow_private_loopback: bool) -> bool {
    let octets = v4.octets();
    let is_benchmark = octets[0] == 198 && (octets[1] & 0xfe) == 18;
    if v4.is_unspecified()
        || octets[0] == 0
        || v4.is_link_local()
        || v4.is_multicast()
        || v4.is_broadcast()
        || is_benchmark
        || octets[0] >= 240
    {
        return true;
    }
    if !allow_private_loopback {
        let is_cgnat = octets[0] == 100 && (octets[1] & 0xc0) == 64;
        if v4.is_loopback() || v4.is_private() || is_cgnat {
            return true;
        }
    }
    false
}

fn is_blocked_v6(v6: Ipv6Addr, allow_private_loopback: bool) -> bool {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_blocked_v4(v4, allow_private_loopback);
    }
    if !v6.is_unspecified() && !v6.is_loopback() {
        if let Some(v4) = v6.to_ipv4() {
            return is_blocked_v4(v4, allow_private_loopback);
        }
    }
    let segs = v6.segments();
    let is_link_local = (segs[0] & 0xffc0) == 0xfe80;
    let is_ec2_metadata = is_cloud_metadata_v6(v6);
    let is_nat64 = segs[0] == 0x0064
        && segs[1] == 0xff9b
        && ((segs[2] == 0 && segs[3] == 0 && segs[4] == 0 && segs[5] == 0) || segs[2] == 1);
    let is_6to4 = segs[0] == 0x2002;
    let is_teredo = segs[0] == 0x2001 && segs[1] == 0x0000;
    let is_documentation = segs[0] == 0x2001 && segs[1] == 0x0db8;
    let is_discard = segs[0] == 0x0100 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0;
    if v6.is_unspecified()
        || v6.is_multicast()
        || is_link_local
        || is_ec2_metadata
        || is_nat64
        || is_6to4
        || is_teredo
        || is_documentation
        || is_discard
    {
        return true;
    }
    if !allow_private_loopback {
        let is_ula = (segs[0] & 0xfe00) == 0xfc00;
        if v6.is_loopback() || is_ula {
            return true;
        }
    }
    false
}

fn is_cloud_metadata_v6(v6: Ipv6Addr) -> bool {
    let segs = v6.segments();
    // Blocks AWS IMDSv6 (`fd00:ec2::254`) and the surrounding `fd00:ec2::/32` range even for local indexers.
    segs[0] == 0xfd00 && segs[1] == 0x0ec2
}

pub(crate) struct SafeDnsResolver {
    pub(crate) allow_private_loopback: bool,
}

impl Resolve for SafeDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        let allow_private = self.allow_private_loopback;
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::time::timeout(
                DNS_LOOKUP_TIMEOUT,
                tokio::net::lookup_host((host.as_str(), 0)),
            )
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("DNS resolution timed out for {host}"),
                )
            })??
            .collect();
            if addrs.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("DNS resolution returned no addresses for {host}"),
                )
                .into());
            }
            for addr in &addrs {
                if is_blocked_ip(addr.ip(), allow_private) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "SSRF blocked: {host} resolved to forbidden IP {}",
                            addr.ip()
                        ),
                    )
                    .into());
                }
            }
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

pub(crate) fn validate_external_https_url(url: &Url) -> Result<(), NetGuardError> {
    if !url.scheme().eq_ignore_ascii_case("https") {
        return Err(NetGuardError::Blocked(format!(
            "HTTPS is required (got {})",
            url.scheme()
        )));
    }
    validate_url_hop(url, false)
}

pub(super) fn validate_url_hop(
    url: &Url,
    allow_private_loopback: bool,
) -> Result<(), NetGuardError> {
    let scheme = url.scheme().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(NetGuardError::Blocked(format!(
            "unsupported URL scheme: {scheme}"
        )));
    }
    match url.host() {
        Some(Host::Ipv4(v4)) => {
            if is_blocked_ip(IpAddr::V4(v4), allow_private_loopback) {
                return Err(NetGuardError::Blocked(format!(
                    "SSRF blocked: target IP {v4} is not allowed"
                )));
            }
        }
        Some(Host::Ipv6(v6)) => {
            if is_blocked_ip(IpAddr::V6(v6), allow_private_loopback) {
                return Err(NetGuardError::Blocked(format!(
                    "SSRF blocked: target IP {v6} is not allowed"
                )));
            }
        }
        Some(Host::Domain(dom)) => {
            if !allow_private_loopback && dom.eq_ignore_ascii_case("localhost") {
                return Err(NetGuardError::Blocked(
                    "SSRF blocked: localhost is not allowed".to_string(),
                ));
            }
        }
        None => {
            return Err(NetGuardError::Blocked("URL missing host".to_string()));
        }
    }
    Ok(())
}

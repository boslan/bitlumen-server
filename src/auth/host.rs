//! Host allowlist for the same-origin owner surface: after a DNS rebind, `Origin` and `Host` both name the attacker's
//! domain, so same-origin alone does not prove the page came from this server.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};

use axum::http::header::HOST;
use axum::http::{HeaderMap, Uri};

/// Names that reach this server without a password, besides IP literals and `localhost`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct OwnerHosts {
    /// `<nodeId>.<direct_domain>`, read from this node's own https candidate URLs.
    pub(crate) node_suffix: Option<String>,
    /// This machine's hostname and `<hostname>.local`, lowercased.
    pub(crate) machine_names: Vec<String>,
}

struct CachedOwnerHosts {
    urls: Vec<String>,
    custom: String,
    tls_suffix: Option<String>,
    hosts: Arc<OwnerHosts>,
}

/// Rebuilds `OwnerHosts` only when the candidate URLs change; the URL list is re-read live so a certificate that lands
/// after start is picked up.
pub(crate) struct OwnerHostCache {
    direct_domain: String,
    machine_names: Vec<String>,
    last: Mutex<CachedOwnerHosts>,
}

impl OwnerHostCache {
    pub(crate) fn new(direct_domain: &str, machine_names: Vec<String>) -> Self {
        let empty = Arc::new(OwnerHosts {
            node_suffix: None,
            machine_names: machine_names.clone(),
        });
        Self {
            direct_domain: direct_domain.to_string(),
            machine_names,
            last: Mutex::new(CachedOwnerHosts {
                urls: Vec::new(),
                custom: String::new(),
                tls_suffix: None,
                hosts: empty,
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn current(&self, candidate_urls: &[String]) -> Arc<OwnerHosts> {
        self.current_with_extra(candidate_urls, "", None)
    }

    pub(crate) fn current_with_extra(
        &self,
        candidate_urls: &[String],
        custom_url: &str,
        tls_info: Option<&crate::acme::TlsInfo>,
    ) -> Arc<OwnerHosts> {
        let extra = custom_url.trim();
        let tls_suffix = tls_node_suffix(tls_info);
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if last.urls != candidate_urls || last.custom != extra || last.tls_suffix != tls_suffix {
            let mut names = self.machine_names.clone();
            if let Some(extra_host) = url::Url::parse(extra)
                .ok()
                .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
                .and_then(|h| host_name(&h))
            {
                if !names.contains(&extra_host) {
                    names.push(extra_host);
                }
            }
            let hosts = OwnerHosts {
                node_suffix: tls_suffix
                    .clone()
                    .or_else(|| node_host_suffix(candidate_urls, &self.direct_domain)),
                machine_names: names,
            };
            *last = CachedOwnerHosts {
                urls: candidate_urls.to_vec(),
                custom: extra.to_string(),
                tls_suffix,
                hosts: Arc::new(hosts),
            };
        }
        last.hosts.clone()
    }
}

fn tls_node_suffix(tls_info: Option<&crate::acme::TlsInfo>) -> Option<String> {
    let info = tls_info?;
    let node_id = info.node_id.as_deref()?.trim().to_ascii_lowercase();
    let domain = info
        .direct_domain
        .as_deref()?
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    (!node_id.is_empty() && !node_id.contains('.') && !domain.is_empty())
        .then(|| format!("{node_id}.{domain}"))
}

/// This machine's own name and `<name>.local`, plus any explicit `BITLUMEN_ALLOWED_HOSTS` entries.
pub(crate) fn machine_host_names(allowed_hosts: &[String]) -> Vec<String> {
    let mut names = Vec::new();
    #[cfg(unix)]
    if let Some(os_host) = crate::sys_unix::unix_hostname() {
        for n in machine_names_from(&os_host) {
            if !names.contains(&n) {
                names.push(n);
            }
        }
    }
    if let Some(raw) = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .or_else(|| std::env::var("HOSTNAME").ok())
    {
        for n in machine_names_from(&raw) {
            if !names.contains(&n) {
                names.push(n);
            }
        }
    }
    for explicit in allowed_hosts {
        if let Some(norm) = host_name(explicit) {
            if !names.contains(&norm) {
                names.push(norm);
            }
        }
    }
    names
}

fn machine_names_from(raw: &str) -> Vec<String> {
    let Some(name) = host_name(raw).filter(|n| n.parse::<IpAddr>().is_err()) else {
        return Vec::new();
    };
    let label = name.split('.').next().unwrap_or_default();
    if label.is_empty() || label == "localhost" {
        return Vec::new();
    }
    let mut names = vec![name.clone(), format!("{label}.local")];
    if label != name {
        names.push(label.to_string());
    }
    names.dedup();
    names
}

/// `<nodeId>.<direct_domain>` taken from this node's own `https://<dashed-ip>.<nodeId>.<direct_domain>` candidate URLs.
pub(crate) fn node_host_suffix(candidate_urls: &[String], direct_domain: &str) -> Option<String> {
    let domain = direct_domain.trim_end_matches('.').to_ascii_lowercase();
    if domain.is_empty() {
        return None;
    }
    let tail = format!(".{domain}");
    candidate_urls
        .iter()
        .filter_map(|u| url::Url::parse(u).ok())
        .filter(|u| u.scheme() == "https")
        .filter_map(|u| u.host_str().map(str::to_ascii_lowercase))
        .find_map(|host| {
            let (_leaf, rest) = host.split_once('.')?;
            let node = rest.strip_suffix(&tail)?;
            (!node.is_empty() && !node.contains('.')).then(|| rest.to_string())
        })
}

/// The one host this request names: exactly one `Host` header, agreeing with the URI authority when both are present.
fn request_host(headers: &HeaderMap, uri: &Uri) -> Option<String> {
    let mut values = headers.get_all(HOST).iter();
    let header = match (values.next(), values.next()) {
        (Some(v), None) => Some(host_name(v.to_str().ok()?)?),
        (None, _) => None,
        (Some(_), Some(_)) => return None,
    };
    let authority = match uri.authority() {
        Some(a) => Some(host_name(a.as_str())?),
        None => None,
    };
    match (header, authority) {
        (Some(h), Some(a)) => (h == a).then_some(h),
        (h, a) => h.or(a),
    }
}

/// Strict IP-literal host and optional non-zero port, requiring a single `Host` header that agrees with `uri.authority()`
/// when both are present. Rejects trailing dots, unbracketed IPv6, zone IDs, and port `0`; normalizes IPv4-mapped IPv6.
pub(crate) fn request_ip_and_port(headers: &HeaderMap, uri: &Uri) -> Option<(IpAddr, Option<u16>)> {
    let mut values = headers.get_all(HOST).iter();
    let header = match (values.next(), values.next()) {
        (Some(v), None) => Some(parse_ip_and_port(v.to_str().ok()?)?),
        (None, _) => None,
        (Some(_), Some(_)) => return None,
    };
    let authority = match uri.authority() {
        Some(a) => Some(parse_ip_and_port(a.as_str())?),
        None => None,
    };
    match (header, authority) {
        (Some(h), Some(a)) => (h == a).then_some(h),
        (h, a) => h.or(a),
    }
}

fn parse_ip_and_port(raw: &str) -> Option<(IpAddr, Option<u16>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('%') || trimmed.ends_with('.') {
        return None;
    }
    let (host, port) = if let Some(rest) = trimmed.strip_prefix('[') {
        let (v6, after) = rest.split_once(']')?;
        let parsed_port = if after.is_empty() {
            None
        } else {
            let p = after.strip_prefix(':')?;
            Some(parse_nonzero_port(p)?)
        };
        let addr = v6.parse::<Ipv6Addr>().ok()?;
        (IpAddr::V6(addr), parsed_port)
    } else {
        let (addr_str, parsed_port) = match trimmed.rsplit_once(':') {
            Some((addr_part, port_part)) => (addr_part, Some(parse_nonzero_port(port_part)?)),
            None => (trimmed, None),
        };
        let addr = addr_str.parse::<Ipv4Addr>().ok()?;
        (IpAddr::V4(addr), parsed_port)
    };
    Some((crate::net_guard::ip::normalize_v4_mapped(host), port))
}

fn parse_nonzero_port(raw: &str) -> Option<u16> {
    if !is_port(raw) {
        return None;
    }
    let parsed: u16 = raw.parse().ok()?;
    (parsed > 0).then_some(parsed)
}

/// Host without port, lowercased, one trailing dot dropped; `None` when malformed.
fn host_name(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let name = if let Some(rest) = raw.strip_prefix('[') {
        let (v6, after) = rest.split_once(']')?;
        if !(after.is_empty() || after.strip_prefix(':').is_some_and(is_port)) {
            return None;
        }
        v6
    } else {
        match raw.rsplit_once(':') {
            Some((name, port)) if is_port(port) => name,
            Some(_) => return None,
            None => raw,
        }
    };
    let name = name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase();
    (!name.is_empty()).then_some(name)
}

fn is_port(s: &str) -> bool {
    !s.is_empty() && s.len() <= 5 && s.bytes().all(|b| b.is_ascii_digit())
}

/// A direct-TLS leaf: compact base36 IPv4 (v2 nodes only) or dashed IPv4/IPv6, the only names the coordinator answers for.
fn is_direct_ip_leaf(leaf: &str, allow_base36: bool) -> bool {
    (allow_base36 && crate::acme::parse_base36_ipv4(leaf).is_some())
        || leaf.replace('-', ".").parse::<Ipv4Addr>().is_ok()
        || leaf.replace('-', ":").parse::<Ipv6Addr>().is_ok()
}

/// IP literals, `localhost`, this machine's own names and `<ip>.<nodeId>.<direct_domain>` — names no outside
/// party can point at this server.
pub(super) fn is_allowed_owner_host(headers: &HeaderMap, uri: &Uri, owner: &OwnerHosts) -> bool {
    let Some(name) = request_host(headers, uri) else {
        return false;
    };
    if name.parse::<IpAddr>().is_ok() || name == "localhost" || name.ends_with(".localhost") {
        return true;
    }
    if owner.machine_names.contains(&name) {
        return true;
    }
    let Some(suffix) = owner.node_suffix.as_deref() else {
        return false;
    };
    let allow_base36 = suffix
        .split('.')
        .next()
        .is_some_and(crate::acme::is_valid_node_id_v2);
    name.strip_suffix(suffix)
        .and_then(|leaf| leaf.strip_suffix('.'))
        .is_some_and(|leaf| is_direct_ip_leaf(leaf, allow_base36))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers_with_host(hosts: &[&str]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for v in hosts {
            h.append(HOST, HeaderValue::from_str(v).unwrap());
        }
        h
    }

    fn owner(suffix: Option<&str>) -> OwnerHosts {
        OwnerHosts {
            node_suffix: suffix.map(str::to_string),
            machine_names: machine_names_from("NAS."),
        }
    }

    fn allowed(host: &str, uri: &str, owner: &OwnerHosts) -> bool {
        let uri: Uri = uri.parse().unwrap();
        let headers = if host.is_empty() {
            HeaderMap::new()
        } else {
            headers_with_host(&[host])
        };
        is_allowed_owner_host(&headers, &uri, owner)
    }

    #[test]
    fn owner_host_allows_loopback_ip_literals_machine_and_own_node_names_only() {
        let known = owner(Some("abc123.d.bitlumen.org"));
        for ok in [
            "127.0.0.1:8090",
            "localhost:8090",
            "LOCALHOST.",
            "app.localhost",
            "192.168.1.5:8090",
            "[::1]:8090",
            "[fe80::1]",
            "nas:8090",
            "NAS.local.",
            "192-168-1-5.abc123.d.bitlumen.org:8090",
            "192-168-1-5.ABC123.d.bitlumen.org.",
            "fd00--5.abc123.d.bitlumen.org",
        ] {
            assert!(allowed(ok, "/api/config", &known), "{ok}");
        }
        for bad in [
            "evil.example",
            "evil.example:8090",
            "127.0.0.1.evil.example",
            "localhost.evil.example",
            "nas.evil.example",
            "router.lan",
            "bitlumen.local",
            "torrent-server",
            "192-168-1-5.other.d.bitlumen.org",
            "x.y.abc123.d.bitlumen.org",
            "evil.abc123.d.bitlumen.org",
            "abc123.d.bitlumen.org",
            "127.0.0.1:80:80",
            "[::1]x",
        ] {
            assert!(!allowed(bad, "/api/config", &known), "{bad}");
        }
        // Without a known node id, direct-domain names are not trusted.
        assert!(!allowed(
            "192-168-1-5.abc123.d.bitlumen.org",
            "/",
            &owner(None)
        ));
        // Two Host headers, a Host disagreeing with the URI authority, or no host at all fail closed.
        let path: Uri = "/api/config".parse().unwrap();
        assert!(!is_allowed_owner_host(
            &headers_with_host(&["127.0.0.1", "evil.example"]),
            &path,
            &known
        ));
        assert!(!allowed(
            "127.0.0.1",
            "http://evil.example/api/config",
            &known
        ));
        assert!(!allowed("", "http://evil.example/api/config", &known));
        assert!(allowed("", "http://127.0.0.1:8090/api/config", &known));
        assert!(allowed("NAS:8090", "http://nas:8090/api/config", &known));
        assert!(!allowed("", "/api/config", &known));
    }

    #[test]
    fn machine_names_are_the_hostname_and_its_dot_local_form() {
        assert_eq!(machine_names_from("NAS\n"), vec!["nas", "nas.local"]);
        assert_eq!(
            machine_names_from("box.home.arpa."),
            vec!["box.home.arpa", "box.local", "box"]
        );
        assert!(machine_names_from("localhost").is_empty());
        assert!(machine_names_from("").is_empty());
        assert!(machine_names_from("10.0.0.2").is_empty());
    }

    #[test]
    fn owner_hosts_are_rebuilt_only_when_candidate_urls_change() {
        let cache = OwnerHostCache::new("d.bitlumen.org", vec!["nas".into()]);
        let before = cache.current(&[]);
        assert_eq!(before.node_suffix, None);
        assert!(Arc::ptr_eq(&before, &cache.current(&[])));
        let urls = vec!["https://192-168-1-5.abc123.d.bitlumen.org:8090".to_string()];
        let after = cache.current(&urls);
        assert_eq!(after.node_suffix.as_deref(), Some("abc123.d.bitlumen.org"));
        assert_eq!(after.machine_names, vec!["nas"]);
        assert!(Arc::ptr_eq(&after, &cache.current(&urls)));
    }

    #[test]
    fn node_suffix_comes_from_own_https_candidate_urls() {
        let urls = vec![
            "http://192.168.1.5:8090".to_string(),
            "https://192-168-1-5.abc123.d.bitlumen.org:8090".to_string(),
        ];
        assert_eq!(
            node_host_suffix(&urls, "d.bitlumen.org").as_deref(),
            Some("abc123.d.bitlumen.org")
        );
        assert_eq!(node_host_suffix(&urls[..1], "d.bitlumen.org"), None);
        assert_eq!(node_host_suffix(&urls, "other.org"), None);

        // The URLs this node really advertises open its owner page through the derived suffix.
        let node_id = "0123456789abcdef01234567";
        let opts = crate::beacon::DirectUrlOpts {
            port: 8090,
            has_tls: true,
            node_id: Some(node_id),
            direct_domain: Some("d.bitlumen.org"),
        };
        let lan: Vec<IpAddr> = vec!["192.168.1.5".parse().unwrap(), "fd00::5".parse().unwrap()];
        let mut advertised = crate::beacon::build_lan_candidate_urls(&lan, opts);
        advertised.extend(crate::beacon::build_public_direct_url(
            Some("198.51.100.7".parse().unwrap()),
            opts,
        ));
        let suffix = node_host_suffix(&advertised, "d.bitlumen.org");
        assert_eq!(
            suffix.as_deref(),
            Some(&*format!("{node_id}.d.bitlumen.org"))
        );
        let hosts = owner(suffix.as_deref());
        for u in &advertised {
            assert!(allowed(u.split_once("://").unwrap().1, "/", &hosts), "{u}");
        }
    }

    #[test]
    fn compact_v2_base36_ipv4_hosts_are_allowed_when_leaf_is_valid() {
        let v2 = "10s0qpt6owckg";
        let hosts = owner(Some("10s0qpt6owckg.d.bitlumen.org"));
        assert!(allowed(
            &format!("1izrsiy.{v2}.d.bitlumen.org:8090"),
            "/",
            &hosts
        ));
        assert!(allowed(
            &format!("1hge14i.{v2}.d.bitlumen.org"),
            "/api/status",
            &hosts
        ));
        assert!(allowed(
            &format!("fd00--5.{v2}.d.bitlumen.org:8090"),
            "/",
            &hosts
        ));
        for bad in [
            format!("evil.{v2}.d.bitlumen.org"),
            format!("01.{v2}.d.bitlumen.org"),
            format!("zzzzzzz.{v2}.d.bitlumen.org"),
            format!("1z141z4.{v2}.d.bitlumen.org"),
        ] {
            assert!(!allowed(&bad, "/api/config", &hosts), "{bad}");
        }
    }

    #[test]
    fn request_ip_and_port_validates_strictly_and_normalizes_v4_mapped() {
        let parse = |host: &str, uri: &str| {
            let u: Uri = uri.parse().unwrap();
            let h = if host.is_empty() {
                HeaderMap::new()
            } else {
                headers_with_host(&[host])
            };
            request_ip_and_port(&h, &u)
        };
        assert_eq!(
            parse("203.0.113.10:8090", "/"),
            Some(("203.0.113.10".parse().unwrap(), Some(8090)))
        );
        assert_eq!(
            parse("203.0.113.10", "/"),
            Some(("203.0.113.10".parse().unwrap(), None))
        );
        assert_eq!(
            parse("[2606:4700:4700::1111]:8090", "/"),
            Some(("2606:4700:4700::1111".parse().unwrap(), Some(8090)))
        );
        assert_eq!(
            parse("[::ffff:203.0.113.10]:8090", "/"),
            Some(("203.0.113.10".parse().unwrap(), Some(8090)))
        );
        assert_eq!(parse("203.0.113.10:0", "/"), None);
        assert_eq!(parse("203.0.113.10:99999", "/"), None);
        assert_eq!(parse("203.0.113.10.", "/"), None);
        assert_eq!(parse("2606:4700:4700::1111", "/"), None);
        assert_eq!(parse("[fe80::1%eth0]:8090", "/"), None);
        assert_eq!(
            parse("203.0.113.10:8090", "http://203.0.113.10:8091/"),
            None
        );
        let dup = headers_with_host(&["203.0.113.10:8090", "203.0.113.10:8090"]);
        assert_eq!(request_ip_and_port(&dup, &"/".parse().unwrap()), None);
    }

    #[test]
    fn owner_host_cache_uses_tls_info_when_candidate_urls_are_empty() {
        let cache = OwnerHostCache::new("d.bitlumen.org", Vec::new());
        assert_eq!(cache.current_with_extra(&[], "", None).node_suffix, None);
        let tls = crate::acme::TlsInfo {
            node_id: Some("10s0qpt6owckg".to_string()),
            direct_domain: Some("d.bitlumen.org".to_string()),
            ..Default::default()
        };
        let hosts = cache.current_with_extra(&[], "", Some(&tls));
        assert_eq!(
            hosts.node_suffix.as_deref(),
            Some("10s0qpt6owckg.d.bitlumen.org")
        );
    }
}

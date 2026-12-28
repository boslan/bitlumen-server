#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use axum::http::HeaderMap;
use source_protocol::net::{client_ip, network_of};
use source_protocol::rate_limit::FixedWindows;
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};

use crate::acme::parse_base36_ipv4;
use crate::beacon::is_private_or_loopback_ip;
use crate::db::v1::V1DeviceAuthRow;
use crate::mux::PeerAddr;

use super::hash_token;

const RATE_WINDOW_MS: i64 = 10 * 60 * 1000;
const DEVICE_ATTEMPT_LIMIT: u64 = 40;
const MAX_AUTH_CACHE_ENTRIES: usize = 1024;
const LABEL_MAX_CHARS: usize = 64;
pub(super) const MAX_CONCURRENT_TOKEN_WAITS: usize = 32;

pub(super) fn clean_kind(raw: Option<&str>) -> Option<String> {
    let lower = raw?.trim().to_ascii_lowercase();
    match lower.as_str() {
        "tv" | "desktop" | "phone" | "tablet" | "other" => Some(lower),
        _ => None,
    }
}

pub(super) fn clean_platform(raw: Option<&str>) -> Option<String> {
    let lower: String = raw?
        .trim()
        .to_ascii_lowercase()
        .chars()
        .take(24)
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    (!lower.is_empty()).then_some(lower)
}

pub(super) fn clean_optional_name(raw: Option<&str>) -> Option<String> {
    let short: String = raw?
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(LABEL_MAX_CHARS)
        .collect();
    let trimmed = short.trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

pub(super) fn extract_client_ip(
    peer: Option<PeerAddr>,
    headers: &HeaderMap,
    trust_proxy: bool,
) -> Option<String> {
    let addr = peer?;
    let forwarded = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok());
    let ip =
        crate::net_guard::ip::normalize_v4_mapped(client_ip(addr.0.ip(), forwarded, trust_proxy)?);
    Some(ip.to_string())
}

pub(super) fn clean_device_key_hash(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if (12..=64).contains(&trimmed.len())
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        Some(hash_token(trimmed))
    } else {
        None
    }
}

pub(super) fn clean_label(raw: Option<String>) -> String {
    let trimmed = raw.unwrap_or_default().trim().to_string();
    let short: String = trimmed
        .chars()
        .filter(|c| !c.is_control())
        .take(LABEL_MAX_CHARS)
        .collect();
    if short.is_empty() {
        "TV".to_string()
    } else {
        short
    }
}

pub(super) fn client_net_key(
    peer: Option<PeerAddr>,
    headers: &HeaderMap,
    trust_proxy: bool,
) -> String {
    let Some(addr) = peer else {
        return "unknown".to_string();
    };
    let forwarded = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok());
    network_of(client_ip(addr.0.ip(), forwarded, trust_proxy))
}

pub(crate) struct DeviceAuthCache {
    map: RwLock<HashMap<String, V1DeviceAuthRow>>,
}

impl DeviceAuthCache {
    pub(super) fn new() -> Self {
        Self {
            map: RwLock::new(HashMap::new()),
        }
    }

    pub(super) fn get(&self, token_hash: &str) -> Option<V1DeviceAuthRow> {
        self.map.read().ok()?.get(token_hash).cloned()
    }

    pub(super) fn insert(&self, token_hash: String, row: V1DeviceAuthRow) {
        if row.revoked_at.is_some() {
            return;
        }
        if let Ok(mut guard) = self.map.write() {
            if guard.len() >= MAX_AUTH_CACHE_ENTRIES && !guard.contains_key(&token_hash) {
                guard.clear();
            }
            guard.insert(token_hash, row);
        }
    }

    pub(super) fn update_activity(&self, token_hash: &str, now_ms: i64, ip: Option<&str>) {
        if let Ok(mut guard) = self.map.write() {
            if let Some(row) = guard.get_mut(token_hash) {
                row.last_seen_at = Some(now_ms);
                if let Some(ip_str) = ip {
                    row.last_ip = Some(ip_str.to_string());
                }
            }
        }
    }

    pub(super) fn invalidate_token(&self, token_hash: &str) {
        if let Ok(mut guard) = self.map.write() {
            guard.remove(token_hash);
        }
    }

    pub(super) fn invalidate_all(&self) {
        if let Ok(mut guard) = self.map.write() {
            guard.clear();
        }
    }
}

pub(super) struct WaitGuard {
    device_code: String,
    in_flight: Arc<Mutex<HashSet<String>>>,
    _permit: OwnedSemaphorePermit,
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = self.in_flight.lock() {
            set.remove(&self.device_code);
        }
    }
}

pub(crate) struct DeviceWaitLimiter {
    code_budget: Mutex<FixedWindows>,
    miss_budget: Mutex<FixedWindows>,
    wait_slots: Arc<Semaphore>,
    in_flight_waits: Arc<Mutex<HashSet<String>>>,
    decision_tx: watch::Sender<u64>,
    closed: Arc<AtomicBool>,
}

impl DeviceWaitLimiter {
    pub(super) fn new() -> Self {
        let (decision_tx, _rx) = watch::channel(0u64);
        Self {
            code_budget: Mutex::new(FixedWindows::new(RATE_WINDOW_MS)),
            miss_budget: Mutex::new(FixedWindows::new(RATE_WINDOW_MS)),
            wait_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_TOKEN_WAITS)),
            in_flight_waits: Arc::new(Mutex::new(HashSet::new())),
            decision_tx,
            closed: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(super) fn allow_code_attempt(&self, net_key: &str, now_ms: i64) -> bool {
        self.code_budget
            .lock()
            .map(|mut w| w.allow(net_key, DEVICE_ATTEMPT_LIMIT, now_ms))
            .unwrap_or(true)
    }

    pub(super) fn is_miss_rate_limited(&self, net_key: &str, now_ms: i64) -> bool {
        self.miss_budget
            .lock()
            .map(|w| !w.has(net_key, DEVICE_ATTEMPT_LIMIT, now_ms))
            .unwrap_or(false)
    }

    pub(super) fn record_miss(&self, net_key: &str, now_ms: i64) {
        if let Ok(mut w) = self.miss_budget.lock() {
            w.bump(net_key, now_ms);
        }
    }

    pub(super) fn try_acquire_wait(&self, device_code: &str) -> Option<WaitGuard> {
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        let permit = self.wait_slots.clone().try_acquire_owned().ok()?;
        let mut set = self.in_flight_waits.lock().ok()?;
        if !set.insert(device_code.to_string()) {
            return None;
        }
        Some(WaitGuard {
            device_code: device_code.to_string(),
            in_flight: self.in_flight_waits.clone(),
            _permit: permit,
        })
    }

    pub(super) fn subscribe_decisions(&self) -> watch::Receiver<u64> {
        self.decision_tx.subscribe()
    }

    pub(super) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(super) fn notify_decision(&self) {
        self.decision_tx.send_modify(|seq| {
            *seq = seq.wrapping_add(1);
        });
    }

    pub(super) fn close_waits(&self) {
        self.closed.store(true, Ordering::Release);
        self.notify_decision();
    }
}

fn strip_host_port(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    match trimmed.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') && port.bytes().all(|b| b.is_ascii_digit()) => {
            host
        }
        _ => trimmed,
    }
}

fn parse_dashed_ip(label: &str) -> Option<IpAddr> {
    if let Some(v4) = parse_base36_ipv4(label) {
        return Some(IpAddr::V4(v4));
    }
    if label.contains("--") {
        let ipv6_str = label.replace('-', ":");
        if let Ok(v6) = ipv6_str.parse::<Ipv6Addr>() {
            return Some(IpAddr::V6(v6));
        }
    }
    let parts: Vec<&str> = label.split('-').collect();
    if parts.len() == 4 {
        let mut octets = [0u8; 4];
        for (idx, part) in parts.iter().enumerate() {
            octets[idx] = part.parse::<u8>().ok()?;
        }
        return Some(IpAddr::V4(Ipv4Addr::from(octets)));
    }
    if parts.len() == 8 {
        let ipv6_str = label.replace('-', ":");
        if let Ok(v6) = ipv6_str.parse::<Ipv6Addr>() {
            return Some(IpAddr::V6(v6));
        }
    }
    None
}

pub(super) fn derive_health_reach(
    host_or_authority: Option<&str>,
    direct_domain: &str,
) -> &'static str {
    let Some(raw) = host_or_authority else {
        return "home";
    };
    let host = strip_host_port(raw)
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty()
        || host == "localhost"
        || host.ends_with(".local")
        || host.ends_with(".lan")
        || host.ends_with(".internal")
        || !host.contains('.')
    {
        return "home";
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return if is_private_or_loopback_ip(ip) {
            "home"
        } else {
            "public"
        };
    }
    let clean_domain = direct_domain.trim_end_matches('.').to_ascii_lowercase();
    let suffix = format!(".{clean_domain}");
    if !clean_domain.is_empty() && host.ends_with(&suffix) {
        if let Some(first_label) = host.split('.').next() {
            if let Some(ip) = parse_dashed_ip(first_label) {
                return if is_private_or_loopback_ip(ip) {
                    "home"
                } else {
                    "public"
                };
            }
        }
    }
    "public"
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn derive_health_reach_handles_lan_public_and_direct_tls_hosts() {
        let dom = "d.bitlumen.org";
        assert_eq!(derive_health_reach(None, dom), "home");
        assert_eq!(derive_health_reach(Some("localhost:8090"), dom), "home");
        assert_eq!(derive_health_reach(Some("127.0.0.1:8090"), dom), "home");
        assert_eq!(derive_health_reach(Some("[::1]:8090"), dom), "home");
        assert_eq!(derive_health_reach(Some("192.168.1.5:8090"), dom), "home");
        assert_eq!(derive_health_reach(Some("nas.local:8090"), dom), "home");
        assert_eq!(
            derive_health_reach(Some("198.51.100.42:8090"), dom),
            "public"
        );
        assert_eq!(
            derive_health_reach(Some("192-168-1-5.node12.d.bitlumen.org:8090"), dom),
            "home"
        );
        assert_eq!(
            derive_health_reach(Some("198-51-100-42.node12.d.bitlumen.org:8090"), dom),
            "public"
        );
        // Base36 v2 label for 192.168.1.5 vs public IPv4.
        let lan_v2 = crate::acme::direct_hostname(
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 5)),
            "abcdefghij012",
            dom,
        )
        .unwrap();
        let pub_v2 = crate::acme::direct_hostname(
            IpAddr::V4(Ipv4Addr::new(198, 51, 100, 42)),
            "abcdefghij012",
            dom,
        )
        .unwrap();
        assert_eq!(derive_health_reach(Some(&lan_v2), dom), "home");
        assert_eq!(derive_health_reach(Some(&pub_v2), dom), "public");
        assert_eq!(
            derive_health_reach(Some("media.example.com"), dom),
            "public"
        );
    }

    #[test]
    fn wait_limiter_enforces_single_flight_cap_and_close() {
        let lim = DeviceWaitLimiter::new();
        let rx = lim.subscribe_decisions();
        let g1 = lim.try_acquire_wait("dc-1");
        assert!(g1.is_some());
        assert!(
            lim.try_acquire_wait("dc-1").is_none(),
            "duplicate wait refused"
        );
        drop(g1);
        assert!(
            lim.try_acquire_wait("dc-1").is_some(),
            "guard drop frees slot"
        );

        let mut held = Vec::new();
        for i in 0..MAX_CONCURRENT_TOKEN_WAITS {
            held.push(lim.try_acquire_wait(&format!("dc-{i}")).unwrap());
        }
        assert!(lim.try_acquire_wait("dc-overflow").is_none());
        drop(held);

        lim.close_waits();
        assert!(lim.is_closed());
        assert!(rx.has_changed().unwrap());
        assert!(lim.try_acquire_wait("dc-after-close").is_none());
    }

    #[test]
    fn auth_cache_updates_activity_and_invalidates() {
        let cache = DeviceAuthCache::new();
        cache.insert(
            "h1".to_string(),
            V1DeviceAuthRow {
                id: "d1".to_string(),
                label: "TV".to_string(),
                revoked_at: None,
                last_seen_at: Some(100),
                last_ip: Some("10.0.0.1".to_string()),
            },
        );
        cache.update_activity("h1", 500, Some("10.0.0.2"));
        let row = cache.get("h1").unwrap();
        assert_eq!(row.last_seen_at, Some(500));
        assert_eq!(row.last_ip.as_deref(), Some("10.0.0.2"));

        cache.invalidate_token("h1");
        assert!(cache.get("h1").is_none());
    }
}

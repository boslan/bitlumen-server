//! Admission: who counts as LAN, per-peer caps, and the global connection permit, decided in one step (see the
//! policy table at the top of `mux.rs`). Admission never closes an existing connection; at a cap it refuses the new one.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::net_guard::ip::{is_local_client_ip, normalize_v4_mapped, v6_prefix_groups};

#[derive(Debug, Clone, Copy)]
pub(super) struct PeerCaps {
    /// All connections together.
    pub(super) total: usize,
    /// One public IPv4 address or IPv6 /64.
    pub(super) per_peer: usize,
    /// One public IPv6 /48, the usual end-site delegation.
    pub(super) per_v6_site: usize,
    /// All public peers together; the rest of `total` stays for LAN peers.
    pub(super) public_total: usize,
    /// One LAN-classified address (a shared /64, a tailnet peer, a local reverse proxy).
    pub(super) per_lan_addr: usize,
}

/// LAN: loopback, private and link-local IPv4, ULA and link-local IPv6, and an IPv6 peer in the
/// same /64 as the server address it reached. Excludes `100.64.0.0/10` (CGNAT / shared tailnets).
pub(super) fn is_lan_peer(peer: IpAddr, local: IpAddr) -> bool {
    is_local_client_ip(peer, Some(local))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum PeerKey {
    Public,
    LanAddr(IpAddr),
    V4(Ipv4Addr),
    V6Net(Ipv6Addr),
    V6Site(Ipv6Addr),
}

/// The two ends of an accepted connection.
#[derive(Debug, Clone, Copy)]
pub(super) struct ConnEnds {
    pub(super) peer: IpAddr,
    /// The server address the peer reached.
    pub(super) local: IpAddr,
}

fn keys_for(ends: ConnEnds, caps: PeerCaps) -> Vec<(PeerKey, usize)> {
    let peer = normalize_v4_mapped(ends.peer);
    if is_lan_peer(peer, ends.local) {
        return vec![(PeerKey::LanAddr(peer), caps.per_lan_addr)];
    }
    let mut keys = vec![(PeerKey::Public, caps.public_total)];
    match peer {
        IpAddr::V4(v4) => keys.push((PeerKey::V4(v4), caps.per_peer)),
        IpAddr::V6(v6) => {
            keys.push((PeerKey::V6Net(v6_prefix_groups(v6, 4)), caps.per_peer));
            keys.push((PeerKey::V6Site(v6_prefix_groups(v6, 3)), caps.per_v6_site));
        }
    }
    keys
}

pub(super) struct ConnPool {
    caps: PeerCaps,
    permits: Arc<Semaphore>,
    counts: Mutex<HashMap<PeerKey, usize>>,
}

/// One admitted connection: its global permit and its peer counts, released together on drop.
pub(super) struct ConnSlot {
    pool: Option<Arc<ConnPool>>,
    keys: Vec<PeerKey>,
    _permit: Option<OwnedSemaphorePermit>,
}

impl ConnPool {
    pub(super) fn new(caps: PeerCaps) -> Arc<Self> {
        Arc::new(Self {
            caps,
            permits: Arc::new(Semaphore::new(caps.total)),
            counts: Mutex::new(HashMap::new()),
        })
    }

    /// Checks every cap and takes the global permit under one lock; `None` refuses the new connection.
    pub(super) fn admit(self: &Arc<Self>, ends: ConnEnds) -> Option<ConnSlot> {
        if normalize_v4_mapped(ends.peer).is_loopback() {
            return Some(ConnSlot {
                pool: None,
                keys: Vec::new(),
                _permit: None,
            });
        }
        let keys = keys_for(ends, self.caps);
        let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        if keys
            .iter()
            .any(|(key, cap)| counts.get(key).copied().unwrap_or(0) >= *cap)
        {
            return None;
        }
        let permit = self.permits.clone().try_acquire_owned().ok()?;
        for (key, _) in &keys {
            *counts.entry(*key).or_insert(0) += 1;
        }
        Some(ConnSlot {
            pool: Some(self.clone()),
            keys: keys.into_iter().map(|(key, _)| key).collect(),
            _permit: Some(permit),
        })
    }
}

impl Drop for ConnSlot {
    fn drop(&mut self) {
        let Some(pool) = &self.pool else {
            return;
        };
        let mut counts = pool.counts.lock().unwrap_or_else(|e| e.into_inner());
        for key in &self.keys {
            if let Some(count) = counts.get_mut(key) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    counts.remove(key);
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    const CAPS: PeerCaps = PeerCaps {
        total: 8,
        per_peer: 2,
        per_v6_site: 3,
        public_total: 5,
        per_lan_addr: 2,
    };
    const SERVER: &str = "2001:db8:aaaa:1::1";

    fn ends(peer: &str) -> ConnEnds {
        ConnEnds {
            peer: peer.parse().unwrap(),
            local: SERVER.parse().unwrap(),
        }
    }

    #[test]
    fn lan_excludes_cgnat_and_covers_private_and_same_v6_prefix() {
        let ip = |s: &str| -> IpAddr { s.parse().unwrap() };
        for (peer, local) in [
            ("192.168.1.20", "192.168.1.5"),
            ("::ffff:10.0.0.2", "10.0.0.1"),
            ("fd00::1", "fd00::2"),
            ("2001:db8:aaaa:1::77", SERVER),
        ] {
            assert!(is_lan_peer(ip(peer), ip(local)), "{peer}");
        }
        for (peer, local) in [
            ("203.0.113.7", "192.168.1.5"),
            ("100.64.0.1", "203.0.113.1"),
            ("100.127.255.254", "203.0.113.1"),
            ("100.128.0.1", "192.168.1.5"),
            ("2001:db8:aaaa:2::77", SERVER),
            ("2001:db8:aaaa:1::77", "192.168.1.5"),
        ] {
            assert!(!is_lan_peer(ip(peer), ip(local)), "{peer}");
        }
    }

    #[test]
    fn loopback_is_exempt_from_pool_and_peer_caps() {
        let pool = ConnPool::new(CAPS);
        let held: Vec<_> = (1..=CAPS.total)
            .filter_map(|i| pool.admit(ends(&format!("192.168.1.{i}"))))
            .collect();
        assert_eq!(held.len(), CAPS.total);
        assert!(pool.admit(ends("192.168.1.99")).is_none());
        let loop_slot = pool.admit(ends("127.0.0.1"));
        assert!(loop_slot.is_some());
        let loop_v6_slot = pool.admit(ends("::1"));
        assert!(loop_v6_slot.is_some());
        drop(held);
    }

    #[test]
    fn at_a_peer_cap_the_new_connection_is_refused_and_none_is_closed() {
        let pool = ConnPool::new(CAPS);
        let a = pool.admit(ends("203.0.113.9")).unwrap();
        let b = pool.admit(ends("203.0.113.9")).unwrap();
        assert!(pool.admit(ends("203.0.113.9")).is_none());
        // Both admitted connections still hold their slots and permits.
        assert_eq!(pool.permits.available_permits(), CAPS.total - 2);
        drop(a);
        let _c = pool.admit(ends("203.0.113.9")).unwrap();
        drop(b);
        assert_eq!(pool.permits.available_permits(), CAPS.total - 1);
    }

    #[test]
    fn caps_count_each_connection_once_per_key() {
        let pool = ConnPool::new(CAPS);
        // The /64 and /48 of an address whose 4th group is 0 are different keys.
        let _a = pool.admit(ends("2001:db8:1:0::1")).unwrap();
        let _b = pool.admit(ends("2001:db8:1:0::2")).unwrap();
        assert!(pool.admit(ends("2001:db8:1:0::3")).is_none(), "/64 cap");
        let _c = pool.admit(ends("2001:db8:1:5::1")).unwrap();
        assert!(pool.admit(ends("2001:db8:1:6::1")).is_none(), "/48 cap");
    }

    #[test]
    fn a_lan_address_is_capped_and_lan_keeps_its_reserve() {
        let pool = ConnPool::new(CAPS);
        let _l1 = pool.admit(ends("192.168.1.20")).unwrap();
        let _l2 = pool.admit(ends("192.168.1.20")).unwrap();
        assert!(
            pool.admit(ends("192.168.1.20")).is_none(),
            "one LAN address is capped"
        );

        // Public peers stop at their share; LAN peers still get the rest of the pool.
        let public: Vec<_> = [
            "198.51.100.1",
            "198.51.100.2",
            "198.51.100.3",
            "198.51.100.4",
            "198.51.100.5",
        ]
        .iter()
        .filter_map(|p| pool.admit(ends(p)))
        .collect();
        assert_eq!(public.len(), 5);
        assert!(
            pool.admit(ends("198.51.100.6")).is_none(),
            "public share full"
        );
        let _l3 = pool.admit(ends("192.168.1.21")).unwrap();
        assert_eq!(pool.permits.available_permits(), 0);
        assert!(
            pool.admit(ends("192.168.1.22")).is_none(),
            "global pool full"
        );
    }
}

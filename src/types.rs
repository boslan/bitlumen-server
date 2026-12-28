#![forbid(unsafe_code)]

use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};

/// 1-based file index within a torrent (`>= 1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct FileIndex(NonZeroU32);

impl FileIndex {
    pub(crate) const FIRST: Self = Self(NonZeroU32::MIN);

    pub(crate) fn new(raw: u32) -> Option<Self> {
        NonZeroU32::new(raw).map(Self)
    }

    pub(crate) fn from_i64(raw: i64) -> Option<Self> {
        u32::try_from(raw).ok().and_then(Self::new)
    }

    #[cfg(test)]
    pub(crate) fn get(self) -> u32 {
        self.0.get()
    }

    pub(crate) fn as_i64(self) -> i64 {
        i64::from(self.0.get())
    }
}

impl fmt::Display for FileIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.get())
    }
}

/// 0-based audio stream ordinal (`>= 0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct AudioOrdinal(u32);

impl AudioOrdinal {
    pub(crate) const FIRST: Self = Self(0);

    #[cfg(test)]
    pub(crate) fn new(raw: u32) -> Self {
        Self(raw)
    }

    pub(crate) fn from_i64(raw: i64) -> Option<Self> {
        u32::try_from(raw).ok().map(Self)
    }

    pub(crate) fn as_usize(self) -> usize {
        self.0 as usize
    }
}

impl fmt::Display for AudioOrdinal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Canonical 20-byte BitTorrent v1 info-hash (`[u8; 20]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub(crate) struct InfoHash([u8; 20]);

impl InfoHash {
    /// Parses a bare 40-char hex or 32-char RFC 4648 base32 info-hash.
    /// Rejects `magnet:` URIs and surrounding noise.
    pub(crate) fn parse_exact(raw: &str) -> Option<Self> {
        let clean = raw.trim();
        if clean.len() == 40 && clean.bytes().all(|b| b.is_ascii_hexdigit()) {
            let decoded = hex::decode(clean).ok()?;
            let bytes: [u8; 20] = decoded.try_into().ok()?;
            return Some(Self(bytes));
        }
        if clean.len() == 32 && clean.bytes().all(is_base32_byte) {
            return decode_base32_bytes(clean).map(Self);
        }
        None
    }

    /// Parses either a bare info-hash or the `urn:btih:` token inside a magnet/link string.
    pub(crate) fn parse_from_link(raw: &str) -> Option<Self> {
        if let Some(direct) = Self::parse_exact(raw) {
            return Some(direct);
        }
        let lower = raw.to_ascii_lowercase();
        let idx = lower.find("urn:btih:")?;
        let rest = raw.get(idx + "urn:btih:".len()..)?;
        let token: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
        Self::parse_exact(&token)
    }

    /// Extracts an info-hash from indexer results (prefers explicit `xt=urn:btih:` before bare `urn:btih:`).
    pub(crate) fn extract_lenient(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(direct) = Self::parse_exact(trimmed) {
            return Some(direct);
        }
        let lower = trimmed.to_ascii_lowercase();
        for (marker, offset) in [("xt=urn:btih:", 12usize), ("urn:btih:", 9usize)] {
            if let Some(pos) = lower.find(marker) {
                if let Some(rest) = trimmed.get(pos + offset..) {
                    let token = rest.split(['&', '#', ' ', '"', '\'']).next().unwrap_or("");
                    if let Some(hash) = Self::parse_exact(token) {
                        return Some(hash);
                    }
                }
            }
        }
        None
    }

    pub(crate) fn as_hex(&self) -> String {
        hex::encode(self.0)
    }
}

impl fmt::Display for InfoHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_hex())
    }
}

/// Single file entry inside a torrent reported by C++ engine FFI and stored in SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TorrentFileStat {
    #[serde(default)]
    pub(crate) id: i64,
    #[serde(default)]
    pub(crate) path: String,
    #[serde(default)]
    pub(crate) length: i64,
}

/// Cached peer endpoint (`{"ip": ..., "port": ...}`) shared between C++ FFI and SQLite peer cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PeerEndpoint {
    pub(crate) ip: String,
    pub(crate) port: u16,
}

impl PeerEndpoint {
    pub(crate) fn format_addr(&self) -> String {
        if let Ok(ip) = self.ip.parse::<IpAddr>() {
            SocketAddr::new(ip, self.port).to_string()
        } else {
            format!("{}:{}", self.ip, self.port)
        }
    }

    pub(crate) fn parse_addr(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(sock) = trimmed.parse::<SocketAddr>() {
            if sock.port() == 0 {
                return None;
            }
            return Some(Self {
                ip: sock.ip().to_string(),
                port: sock.port(),
            });
        }
        let (ip_part, port_part) = trimmed.rsplit_once(':')?;
        let ip = ip_part.trim_start_matches('[').trim_end_matches(']');
        if ip.is_empty() {
            return None;
        }
        let port = port_part.parse::<u16>().ok().filter(|&p| p > 0)?;
        Some(Self {
            ip: ip.to_string(),
            port,
        })
    }
}

pub(crate) fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

pub(crate) fn is_http_or_https(s: &str) -> bool {
    starts_with_ignore_ascii_case(s, "http://") || starts_with_ignore_ascii_case(s, "https://")
}

fn is_base32_byte(b: u8) -> bool {
    matches!(b, b'A'..=b'Z' | b'a'..=b'z' | b'2'..=b'7')
}

fn decode_base32_bytes(text: &str) -> Option<[u8; 20]> {
    if text.len() != 32 {
        return None;
    }
    let mut out = [0u8; 20];
    let mut bits: u8 = 0;
    let mut value: u32 = 0;
    let mut idx = 0usize;
    for b in text.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a',
            b'2'..=b'7' => b - b'2' + 26,
            _ => return None,
        };
        value = (value << 5) | u32::from(val);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            let slot = out.get_mut(idx)?;
            *slot = ((value >> bits) & 0xff) as u8;
            idx += 1;
            value &= (1 << bits) - 1;
        }
    }
    if idx == 20 {
        Some(out)
    } else {
        None
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn info_hash_exact_vs_magnet_and_utf8_safety() {
        let hex40 = "0123456789ABCDEF0123456789ABCDEF01234567";
        assert_eq!(
            InfoHash::parse_exact(hex40).unwrap().as_hex(),
            "0123456789abcdef0123456789abcdef01234567"
        );
        // 32 'A's = 20 zero bytes
        assert_eq!(
            InfoHash::parse_exact(&"A".repeat(32)).unwrap().as_hex(),
            "0".repeat(40)
        );
        let magnet = format!("magnet:?xt=urn:btih:{hex40}&tr=https://tracker.invalid");
        assert!(InfoHash::parse_exact(&magnet).is_none());
        assert_eq!(
            InfoHash::parse_from_link(&magnet).unwrap().as_hex(),
            "0123456789abcdef0123456789abcdef01234567"
        );
        // Multibyte UTF-8 input shorter than prefix byte length never panics.
        assert!(!starts_with_ignore_ascii_case("абв", "https://"));
        assert!(InfoHash::extract_lenient("привет").is_none());
    }

    #[test]
    fn peer_endpoint_roundtrip_ipv4_and_ipv6() {
        let v4 = PeerEndpoint {
            ip: "1.2.3.4".to_string(),
            port: 6881,
        };
        assert_eq!(v4.format_addr(), "1.2.3.4:6881");
        assert_eq!(PeerEndpoint::parse_addr("1.2.3.4:6881"), Some(v4));

        let v6 = PeerEndpoint {
            ip: "2001:db8::1".to_string(),
            port: 51413,
        };
        assert_eq!(v6.format_addr(), "[2001:db8::1]:51413");
        assert_eq!(PeerEndpoint::parse_addr("[2001:db8::1]:51413"), Some(v6));
        assert!(PeerEndpoint::parse_addr("1.2.3.4:0").is_none());
    }

    #[test]
    fn file_index_and_audio_ordinal_enforce_bounds() {
        assert_eq!(FileIndex::FIRST.get(), 1);
        assert_eq!(FileIndex::FIRST.as_i64(), 1);
        assert!(FileIndex::new(0).is_none());
        assert!(FileIndex::from_i64(0).is_none());
        assert!(FileIndex::from_i64(-1).is_none());
        assert_eq!(FileIndex::from_i64(4).unwrap().get(), 4);

        assert_eq!(AudioOrdinal::FIRST.as_usize(), 0);
        assert!(AudioOrdinal::from_i64(-1).is_none());
        assert_eq!(AudioOrdinal::from_i64(2).unwrap().as_usize(), 2);
    }
}

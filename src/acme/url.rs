use std::net::{IpAddr, Ipv4Addr};
use std::num::NonZeroU32;
use std::time::{SystemTime, UNIX_EPOCH};

use ring::pbkdf2;
use sha2::{Digest, Sha256};

use super::AcmeError;

pub(super) const NODE_ID_HEX_LEN: usize = 24;
pub(super) const NODE_ID_V2_LEN: usize = 13;
const NODE_ID_V2_SALT: &[u8] = b"bitlumen:node-id:v2";
const NODE_ID_V2_ITERATIONS: NonZeroU32 = match NonZeroU32::new(100_000) {
    Some(n) => n,
    None => NonZeroU32::MIN,
};
const BASE36_ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NodeIdVersion {
    V1,
    V2,
}

pub(super) fn node_id_of_secret(node_secret: &str) -> String {
    let digest = Sha256::digest(node_secret.as_bytes());
    hex::encode(&digest[..NODE_ID_HEX_LEN / 2])
}

pub(super) fn node_id_v2_of_secret(node_secret: &str) -> String {
    let mut out = [0u8; 8];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        NODE_ID_V2_ITERATIONS,
        NODE_ID_V2_SALT,
        node_secret.as_bytes(),
        &mut out,
    );
    encode_base36(u64::from_be_bytes(out), NODE_ID_V2_LEN)
}

fn encode_base36(mut value: u64, min_width: usize) -> String {
    let mut digits = Vec::with_capacity(14);
    if value == 0 {
        digits.push(b'0');
    } else {
        while value > 0 {
            let rem = (value % 36) as usize;
            if let Some(&ch) = BASE36_ALPHABET.get(rem) {
                digits.push(ch);
            }
            value /= 36;
        }
        digits.reverse();
    }
    if digits.len() < min_width {
        let mut padded = vec![b'0'; min_width - digits.len()];
        padded.extend_from_slice(&digits);
        digits = padded;
    }
    String::from_utf8(digits).unwrap_or_default()
}

pub(super) fn validate_acme_url(raw: &str, enforce_https: bool) -> Result<(), AcmeError> {
    let parsed =
        reqwest::Url::parse(raw.trim()).map_err(|e| AcmeError(format!("invalid ACME URL: {e}")))?;
    if enforce_https {
        crate::net_guard::validate_external_https_url(&parsed)
            .map_err(|e| AcmeError(format!("blocked ACME URL: {e}")))?;
    } else if !matches!(parsed.scheme(), "http" | "https") {
        return Err(AcmeError(format!(
            "unsupported ACME URL scheme: {}",
            parsed.scheme()
        )));
    }
    Ok(())
}

pub(super) fn is_valid_node_id_v1(value: &str) -> bool {
    value.len() == NODE_ID_HEX_LEN
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn is_valid_node_id_v2(value: &str) -> bool {
    value.len() == NODE_ID_V2_LEN
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'z'))
}

pub(super) fn is_valid_node_id(value: &str) -> bool {
    is_valid_node_id_v1(value) || is_valid_node_id_v2(value)
}

pub(super) fn base36_ipv4(v4: Ipv4Addr) -> Option<String> {
    if v4.octets()[0] == 0 {
        return None;
    }
    Some(encode_base36(u64::from(u32::from(v4)), 1))
}

pub(crate) fn parse_base36_ipv4(label: &str) -> Option<Ipv4Addr> {
    if !(5..=7).contains(&label.len()) || label.starts_with('0') {
        return None;
    }
    if !label
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'z'))
    {
        return None;
    }
    u32::from_str_radix(label, 36)
        .ok()
        .filter(|&n| n >= 0x0100_0000)
        .map(Ipv4Addr::from)
}

pub(super) fn dashed_ip(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, d] = v4.octets();
            format!("{a}-{b}-{c}-{d}")
        }
        IpAddr::V6(v6) => {
            let mut dashed = v6.to_string().to_ascii_lowercase().replace(':', "-");
            if let Some(rest) = dashed.strip_prefix("--") {
                let tail_groups = rest.split('-').filter(|s| !s.is_empty()).count();
                dashed = if tail_groups == 7 {
                    format!("0-{rest}")
                } else {
                    format!("0--{rest}")
                };
            }
            if let Some(head) = dashed.strip_suffix("--") {
                let head_groups = head.split('-').filter(|s| !s.is_empty()).count();
                dashed = if head_groups == 7 {
                    format!("{head}-0")
                } else {
                    format!("{head}--0")
                };
            }
            dashed
        }
    }
}

pub(crate) fn direct_hostname(ip: IpAddr, node_id: &str, domain: &str) -> Option<String> {
    if !is_valid_node_id(node_id) {
        return None;
    }
    let clean_domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    if clean_domain.is_empty() {
        return None;
    }
    let leaf = match (ip, is_valid_node_id_v2(node_id)) {
        (IpAddr::V4(v4), true) => base36_ipv4(v4).unwrap_or_else(|| dashed_ip(ip)),
        _ => dashed_ip(ip),
    };
    Some(format!("{leaf}.{node_id}.{clean_domain}"))
}

/// Derives a `mailto:` ACME account contact from the base certificate domain.
/// Google Trust Services rejects `newAccount` requests without a `contact` list.
pub(super) fn default_acme_contact(domain: &str) -> String {
    let trimmed = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    let labels: Vec<&str> = trimmed.split('.').filter(|s| !s.is_empty()).collect();
    let registrable = if labels.len() >= 2 {
        format!("{}.{}", labels[labels.len() - 2], labels[labels.len() - 1])
    } else {
        labels.first().copied().unwrap_or("localhost").to_string()
    };
    format!("mailto:acme@{registrable}")
}

pub(super) fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

pub(super) fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn dashed_ip_canonicalizes_ipv6_edges() {
        assert_eq!(dashed_ip("1.2.3.4".parse().unwrap()), "1-2-3-4");
        assert_eq!(dashed_ip("::1".parse().unwrap()), "0--1");
        assert_eq!(dashed_ip("fe80::".parse().unwrap()), "fe80--0");
        assert_eq!(dashed_ip("::".parse().unwrap()), "0--0");
    }

    #[test]
    fn truncate_chars_handles_multibyte_utf8_boundaries() {
        let s = "abc🚀def";
        assert_eq!(truncate_chars(s, 4), "abc🚀");
        assert_eq!(truncate_chars(s, 3), "abc");
        assert_eq!(truncate_chars(s, 20), s);
    }

    #[test]
    fn default_acme_contact_derives_registrable_domain() {
        assert_eq!(
            default_acme_contact("d.bitlumen.org"),
            "mailto:acme@bitlumen.org"
        );
        assert_eq!(
            default_acme_contact("bitlumen.org."),
            "mailto:acme@bitlumen.org"
        );
        assert_eq!(
            default_acme_contact("  SUB.D.BITLUMEN.ORG  "),
            "mailto:acme@bitlumen.org"
        );
        assert_eq!(default_acme_contact("localhost"), "mailto:acme@localhost");
    }

    #[test]
    fn v2_node_id_matches_cross_language_vector() {
        let secret = "bitlumen-test-vector-secret-0123456789abcdef";
        assert_eq!(node_id_of_secret(secret), "7acb1c8bbf5a7dc4fe7bdcbd");
        assert_eq!(node_id_v2_of_secret(secret), "10s0qpt6owckg");
    }

    #[test]
    fn base36_ipv4_round_trips_and_rejects_invalid_labels() {
        for (ip, label) in [
            ("198.51.100.42", "1izrsiy"),
            ("192.168.1.50", "1hge14i"),
            ("203.0.113.10", "1kbq70q"),
            ("1.0.0.0", "9zlds"),
            ("255.255.255.255", "1z141z3"),
        ] {
            let parsed: Ipv4Addr = ip.parse().unwrap();
            assert_eq!(base36_ipv4(parsed).as_deref(), Some(label));
            assert_eq!(parse_base36_ipv4(label), Some(parsed));
        }
        assert_eq!(base36_ipv4("0.0.0.0".parse().unwrap()), None);
        for bad in [
            "",
            "0",
            "evil",
            "www",
            "00",
            "0a",
            "1z141z4",
            "zzzzzzz",
            "1IZRSIY",
            "198-51-100-42",
        ] {
            assert_eq!(parse_base36_ipv4(bad), None, "expected None for {bad}");
        }
    }

    #[test]
    fn direct_hostname_switches_ipv4_encoding_by_node_id_version() {
        let v1 = "7acb1c8bbf5a7dc4fe7bdcbd";
        let v2 = "10s0qpt6owckg";
        let ip: IpAddr = "198.51.100.42".parse().unwrap();
        assert_eq!(
            direct_hostname(ip, v2, "d.bitlumen.org").as_deref(),
            Some("1izrsiy.10s0qpt6owckg.d.bitlumen.org")
        );
        assert_eq!(
            direct_hostname(ip, v1, "d.bitlumen.org").as_deref(),
            Some("198-51-100-42.7acb1c8bbf5a7dc4fe7bdcbd.d.bitlumen.org")
        );
        let v6: IpAddr = "fd00::1".parse().unwrap();
        assert_eq!(
            direct_hostname(v6, v2, "d.bitlumen.org").as_deref(),
            Some("fd00--1.10s0qpt6owckg.d.bitlumen.org")
        );
    }
}

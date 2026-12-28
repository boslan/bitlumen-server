use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ring::rand::{SecureRandom, SystemRandom};

/// Unambiguous 31-char alphabet (omits 0/O and 1/I/L).
pub const USER_CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
pub const USER_CODE_LEN: usize = 8;

/// Strips non-ASCII-alphanumeric chars BEFORE uppercasing so `ß` does not become `SS`.
pub fn normalize_user_code(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

pub fn format_user_code(raw: &str) -> String {
    if raw.len() == 4 {
        if let (Some(head), Some(tail)) = (raw.get(..2), raw.get(2..)) {
            return format!("{head}-{tail}");
        }
    }
    match (raw.get(..4), raw.get(4..)) {
        (Some(head), Some(tail)) if !tail.is_empty() => format!("{head}-{tail}"),
        _ => raw.to_string(),
    }
}

pub fn generate_user_code() -> String {
    let rng = SystemRandom::new();
    let limit = 256 - (256 % USER_CODE_ALPHABET.len());
    let mut out = String::with_capacity(USER_CODE_LEN);
    let mut buf = [0u8; 16];
    while out.len() < USER_CODE_LEN {
        if rng.fill(&mut buf).is_err() {
            break;
        }
        for &b in &buf {
            if usize::from(b) < limit && out.len() < USER_CODE_LEN {
                let idx = usize::from(b) % USER_CODE_ALPHABET.len();
                if let Some(&ch) = USER_CODE_ALPHABET.get(idx) {
                    out.push(char::from(ch));
                }
            }
        }
    }
    out
}

/// Generates a 4-digit visual pairing code (`0000..=9999`) without modulo bias.
/// Intended only for single-owner servers where approval is Owner-Console-only.
pub fn generate_short_numeric_code() -> String {
    let rng = SystemRandom::new();
    let mut buf = [0u8; 2];
    loop {
        if rng.fill(&mut buf).is_err() {
            return "0000".to_string();
        }
        let val = u16::from_be_bytes(buf);
        if val < 60_000 {
            return format!("{:04}", val % 10_000);
        }
    }
}

pub fn generate_token_bytes<const N: usize>() -> String {
    let rng = SystemRandom::new();
    let mut buf = [0u8; N];
    let _ = rng.fill(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn user_code_normalize_and_format() {
        assert_eq!(normalize_user_code("ab-cd efß2"), "ABCDEF2");
        assert_eq!(format_user_code("ABCDEFGH"), "ABCD-EFGH");
        assert_eq!(format_user_code("4279"), "42-79");
        assert_eq!(format_user_code("42"), "42");
        let code = generate_user_code();
        assert_eq!(code.len(), USER_CODE_LEN);
        assert!(code.bytes().all(|b| USER_CODE_ALPHABET.contains(&b)));
        let short = generate_short_numeric_code();
        assert_eq!(short.len(), 4);
        assert!(short.bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(generate_token_bytes::<32>().len(), 43);
    }
}

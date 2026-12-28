use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use hmac::{Hmac, Mac};
use sha2::Sha256;

pub const SIGNED_LIFE_SEC: i64 = 6 * 3600;

type HmacSha256 = Hmac<Sha256>;

pub fn sign_url(secret: &[u8], id: &str, exp: i64) -> String {
    // HMAC accepts any key length; `new_from_slice` is infallible for HMAC-SHA256.
    let mut mac = HmacSha256::new_from_slice(secret).unwrap_or_else(|_| unreachable!());
    mac.update(format!("{id}.{exp}").as_bytes());
    let tag = mac.finalize().into_bytes();
    URL_SAFE_NO_PAD.encode(tag)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlAuth {
    Valid,
    Expired,
    Invalid,
}

#[derive(Debug, Clone, Copy)]
pub struct SignedUrl<'a> {
    pub id: &'a str,
    pub exp: i64,
    pub sig: &'a str,
}

pub fn verify_url_status(secret: &[u8], url: SignedUrl<'_>, now_ms: i64) -> UrlAuth {
    if url.exp <= 0 {
        return UrlAuth::Invalid;
    }
    let Some(exp_ms) = url.exp.checked_mul(1000) else {
        return UrlAuth::Invalid;
    };
    let want = sign_url(secret, url.id, url.exp);
    let a = url.sig.as_bytes();
    let b = want.as_bytes();
    if a.len() != b.len() {
        return UrlAuth::Invalid;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    if diff != 0 {
        return UrlAuth::Invalid;
    }
    // Check expiry after constant-time HMAC verification so forged signatures never leak expiry as 410.
    if now_ms >= exp_ms {
        UrlAuth::Expired
    } else {
        UrlAuth::Valid
    }
}

#[allow(clippy::too_many_arguments)]
pub fn verify_url(secret: &[u8], id: &str, exp: i64, sig: &str, now_ms: i64) -> bool {
    verify_url_status(secret, SignedUrl { id, exp, sig }, now_ms) == UrlAuth::Valid
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_and_verify_respects_expiry_and_tampering() {
        let secret = b"0123456789abcdef0123456789abcdef";
        let exp = 1_800_000_000;
        let sig = sign_url(secret, "3f9a0c2e5b7d1a44", exp);
        assert!(verify_url(
            secret,
            "3f9a0c2e5b7d1a44",
            exp,
            &sig,
            (exp - 10) * 1000
        ));
        assert!(!verify_url(
            secret,
            "3f9a0c2e5b7d1a44",
            exp,
            &sig,
            exp * 1000
        ));
        assert!(!verify_url(
            secret,
            "3f9a0c2e5b7d1a45",
            exp,
            &sig,
            (exp - 10) * 1000
        ));
        assert!(!verify_url(
            secret,
            "3f9a0c2e5b7d1a44",
            exp + 1,
            &sig,
            (exp - 10) * 1000
        ));
        assert!(!verify_url(
            secret,
            "3f9a0c2e5b7d1a44",
            exp,
            "bad",
            (exp - 10) * 1000
        ));
    }

    #[test]
    fn verify_url_status_distinguishes_valid_expired_and_invalid() {
        let secret = b"0123456789abcdef0123456789abcdef";
        let exp = 1_800_000_000;
        let sig = sign_url(secret, "3f9a0c2e5b7d1a44", exp);
        let check =
            |id, exp, sig, now_ms| verify_url_status(secret, SignedUrl { id, exp, sig }, now_ms);
        assert_eq!(
            check("3f9a0c2e5b7d1a44", exp, &sig, (exp - 10) * 1000),
            UrlAuth::Valid
        );
        assert_eq!(
            check("3f9a0c2e5b7d1a44", exp, &sig, exp * 1000),
            UrlAuth::Expired
        );
        assert_eq!(
            check("3f9a0c2e5b7d1a44", exp, &sig, (exp + 60) * 1000),
            UrlAuth::Expired
        );
        // Forged or mismatched signature with an old timestamp stays Invalid, never Expired.
        assert_eq!(
            check("3f9a0c2e5b7d1a44", 1, &sig, exp * 1000),
            UrlAuth::Invalid
        );
        assert_eq!(
            check("3f9a0c2e5b7d1a44", exp, "bad", (exp + 60) * 1000),
            UrlAuth::Invalid
        );
        assert_eq!(
            check("3f9a0c2e5b7d1a45", exp, &sig, (exp + 60) * 1000),
            UrlAuth::Invalid
        );
        assert_eq!(check("3f9a0c2e5b7d1a44", 0, &sig, 1000), UrlAuth::Invalid);
        assert_eq!(
            check("3f9a0c2e5b7d1a44", i64::MAX, &sig, 1000),
            UrlAuth::Invalid
        );
    }
}

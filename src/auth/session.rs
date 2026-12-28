#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::sync::Mutex;

use axum::http::header::COOKIE;
use axum::http::{HeaderMap, HeaderValue};
use sha2::{Digest, Sha256};
use source_protocol::otp::generate_token_bytes;
use source_protocol::rate_limit::FixedWindows;

pub(crate) const SESSION_COOKIE: &str = "bitlumen_session";
const SESSION_TTL_MS: i64 = 30 * 86_400_000;
const MAX_SESSIONS: usize = 256;
const LOGIN_WINDOW_MS: i64 = 60_000;
const LOGIN_FAIL_LIMIT: u64 = 5;

fn hash_session_token(raw: &str) -> String {
    hex::encode(Sha256::digest(raw.as_bytes()))
}

fn read_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        if let Some((k, v)) = part.split_once('=') {
            if k.trim() == name {
                let val = v.trim();
                return (!val.is_empty()).then(|| val.to_string());
            }
        }
    }
    None
}

pub(crate) struct OwnerSessions {
    sessions: Mutex<HashMap<String, i64>>,
    login_fails: Mutex<FixedWindows>,
}

impl Default for OwnerSessions {
    fn default() -> Self {
        Self::new()
    }
}

impl OwnerSessions {
    pub(crate) fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            login_fails: Mutex::new(FixedWindows::new(LOGIN_WINDOW_MS)),
        }
    }

    pub(crate) fn create_session(&self, now_ms: i64) -> String {
        let raw = generate_token_bytes::<32>();
        let key = hash_session_token(&raw);
        let exp = now_ms.saturating_add(SESSION_TTL_MS);
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, v| *v > now_ms);
        while map.len() >= MAX_SESSIONS {
            let Some(oldest) = map.iter().min_by_key(|(_, v)| **v).map(|(k, _)| k.clone()) else {
                break;
            };
            map.remove(&oldest);
        }
        map.insert(key, exp);
        raw
    }

    pub(crate) fn verify_cookie(&self, headers: &HeaderMap, now_ms: i64) -> bool {
        let Some(raw) = read_cookie(headers, SESSION_COOKIE) else {
            return false;
        };
        let key = hash_session_token(&raw);
        let map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&key).is_some_and(|exp| *exp > now_ms)
    }

    pub(crate) fn revoke_cookie(&self, headers: &HeaderMap) {
        let Some(raw) = read_cookie(headers, SESSION_COOKIE) else {
            return;
        };
        let key = hash_session_token(&raw);
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
    }

    pub(crate) fn clear_all(&self) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub(crate) fn is_login_limited(&self, net_key: &str, now_ms: i64) -> bool {
        !self
            .login_fails
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .has(net_key, LOGIN_FAIL_LIMIT, now_ms)
    }

    pub(crate) fn record_login_fail(&self, net_key: &str, now_ms: i64) {
        self.login_fails
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .bump(net_key, now_ms);
    }

    pub(crate) fn set_cookie_header(token: &str, secure: bool) -> HeaderValue {
        let sec = if secure { "; Secure" } else { "" };
        let val = format!(
            "{SESSION_COOKIE}={token}; Max-Age={}; Path=/; HttpOnly; SameSite=Strict{sec}",
            SESSION_TTL_MS / 1000
        );
        HeaderValue::from_str(&val).unwrap_or_else(|_| HeaderValue::from_static(""))
    }

    pub(crate) fn clear_cookie_header(secure: bool) -> HeaderValue {
        let sec = if secure { "; Secure" } else { "" };
        let val = format!("{SESSION_COOKIE}=; Max-Age=0; Path=/; HttpOnly; SameSite=Strict{sec}");
        HeaderValue::from_str(&val).unwrap_or_else(|_| HeaderValue::from_static(""))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn cookie_headers(token: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            COOKIE,
            HeaderValue::from_str(&format!("other=1; {SESSION_COOKIE}={token}")).unwrap(),
        );
        h
    }

    #[test]
    fn session_lifecycle_expiry_revoke_clear_and_rate_limit() {
        let store = OwnerSessions::new();
        let t0 = 1_700_000_000_000;
        let tok1 = store.create_session(t0);
        let h1 = cookie_headers(&tok1);
        assert!(store.verify_cookie(&h1, t0 + 1000));
        assert!(!store.verify_cookie(&h1, t0 + SESSION_TTL_MS));
        assert!(!store.verify_cookie(&cookie_headers("wrong"), t0 + 1000));

        store.revoke_cookie(&h1);
        assert!(!store.verify_cookie(&h1, t0 + 1000));

        let tok2 = store.create_session(t0);
        assert!(store.verify_cookie(&cookie_headers(&tok2), t0 + 1000));
        store.clear_all();
        assert!(!store.verify_cookie(&cookie_headers(&tok2), t0 + 1000));

        let hdr = OwnerSessions::set_cookie_header(&tok2, true);
        let s = hdr.to_str().unwrap();
        assert!(s.contains("HttpOnly") && s.contains("SameSite=Strict") && s.contains("Secure"));
        let clr = OwnerSessions::clear_cookie_header(false);
        assert!(clr.to_str().unwrap().contains("Max-Age=0"));

        for _ in 0..LOGIN_FAIL_LIMIT {
            assert!(!store.is_login_limited("10.0.0.0/24", t0));
            store.record_login_fail("10.0.0.0/24", t0);
        }
        assert!(store.is_login_limited("10.0.0.0/24", t0 + 1000));
        assert!(!store.is_login_limited("10.0.0.0/24", t0 + LOGIN_WINDOW_MS + 1));
    }
}

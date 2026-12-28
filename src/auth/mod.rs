#![forbid(unsafe_code)]

mod cors;
mod host;
pub(crate) mod session;

use std::net::IpAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, Response, StatusCode};
use axum::response::IntoResponse;
use sha2::{Digest, Sha256};

use crate::config::AppConfig;
use crate::db::BitlumenSettings;
use crate::error::{ApiError, LocalErrorCode};
use crate::mux::{LocalAddr, PeerAddr};
use crate::net_guard::ip::{is_local_client_ip, normalize_v4_mapped};

pub(crate) use cors::{apply_viewer_cors_headers, extract_info_hash, normalize_info_hash};
use cors::{
    decode_request_path, is_local_protected_path, is_owner_surface_path, is_same_origin_header,
};
use host::is_allowed_owner_host;
pub(crate) use host::{machine_host_names, request_ip_and_port, OwnerHostCache, OwnerHosts};
pub(crate) use session::OwnerSessions;

#[derive(Debug, Clone, Default)]
pub(crate) struct AuthConfig {
    pub(crate) password: String,
    pub(crate) trust_proxy: bool,
    pub(crate) owner_hosts: Arc<OwnerHosts>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AuthOutcome {
    pub(crate) with_cors: bool,
    pub(crate) owner_verified: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OwnerSurfaceVerified(pub(crate) bool);

impl AuthConfig {
    pub(crate) fn from_runtime(
        cfg: &AppConfig,
        settings: &BitlumenSettings,
        owner_hosts: Arc<OwnerHosts>,
    ) -> Self {
        let password = settings
            .effective_password(cfg.auth_password.as_deref())
            .to_string();
        Self {
            password,
            trust_proxy: cfg.trust_proxy,
            owner_hosts,
        }
    }
}

fn parse_ip_str(raw: &str) -> Option<IpAddr> {
    let trimmed = raw.trim();
    let without_zone = trimmed.split('%').next().unwrap_or(trimmed);
    without_zone.parse::<IpAddr>().ok().map(normalize_v4_mapped)
}

fn validated_proxy_ip(headers: &HeaderMap) -> Option<IpAddr> {
    if let Some(xff) = headers
        .get_all("x-forwarded-for")
        .iter()
        .next_back()
        .and_then(|v| v.to_str().ok())
    {
        return xff.split(',').next_back().and_then(parse_ip_str);
    }
    for name in ["x-real-ip", "cf-connecting-ip"] {
        if let Some(raw) = headers
            .get_all(name)
            .iter()
            .next_back()
            .and_then(|v| v.to_str().ok())
        {
            if let Some(ip) = parse_ip_str(raw) {
                return Some(ip);
            }
        }
    }
    None
}

fn effective_ip_for_unconfigured_check(
    headers: &HeaderMap,
    peer_ip: IpAddr,
    local_ip: Option<IpAddr>,
    trust_proxy: bool,
) -> IpAddr {
    let peer = normalize_v4_mapped(peer_ip);
    // Only let a trusted local proxy report a stricter public client IP; never downgrade a public peer to LAN.
    if trust_proxy && is_local_client_ip(peer, local_ip) {
        if let Some(forwarded) = validated_proxy_ip(headers) {
            return forwarded;
        }
    }
    peer
}

pub(crate) fn constant_time_eq(a: &str, b: &str) -> bool {
    let da = Sha256::digest(a.as_bytes());
    let db = Sha256::digest(b.as_bytes());
    let mut diff = 0u8;
    for (x, y) in da.iter().zip(db.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(crate) fn enforce_auth_and_cors(
    req: &Request<Body>,
    auth: &AuthConfig,
    sessions: &OwnerSessions,
) -> Result<AuthOutcome, Box<Response<Body>>> {
    let Some(decoded_path) = decode_request_path(req.uri().path()) else {
        return Err(Box::new(
            ApiError::bad_request("bad_request").into_response(),
        ));
    };

    // Surface 1: open Source Protocol v1.2 endpoints handle Bearer/HMAC auth themselves.
    if decoded_path.starts_with("/api/v1/") {
        if *req.method() == Method::OPTIONS {
            let mut res = StatusCode::NO_CONTENT.into_response();
            apply_viewer_cors_headers(res.headers_mut());
            return Err(Box::new(res));
        }
        return Ok(AuthOutcome {
            with_cors: true,
            owner_verified: false,
        });
    }

    // Surface 2: strictly same-origin Owner UI and /api/local/* (zero CORS, zero PNA).
    if !is_owner_surface_path(&decoded_path) {
        return Ok(AuthOutcome {
            with_cors: false,
            owner_verified: false,
        });
    }

    if !is_same_origin_header(req.headers(), req.uri()) {
        return Err(Box::new(
            ApiError::Local(LocalErrorCode::Forbidden).into_response(),
        ));
    }

    if *req.method() == Method::OPTIONS {
        return Err(Box::new(StatusCode::NO_CONTENT.into_response()));
    }

    if auth.password.is_empty() {
        return enforce_passwordless_owner(req, auth);
    }

    let signed_in = sessions.verify_cookie(req.headers(), crate::v1::now_ms());
    if is_local_protected_path(&decoded_path) && !signed_in {
        return Err(Box::new(
            ApiError::Unauthorized("unauthorized").into_response(),
        ));
    }
    Ok(AuthOutcome {
        with_cors: false,
        owner_verified: signed_in,
    })
}

fn enforce_passwordless_owner(
    req: &Request<Body>,
    auth: &AuthConfig,
) -> Result<AuthOutcome, Box<Response<Body>>> {
    if !is_allowed_owner_host(req.headers(), req.uri(), &auth.owner_hosts) {
        return Err(Box::new(
            (
                StatusCode::MISDIRECTED_REQUEST,
                axum::Json(source_protocol::wire::ErrorBody::code("forbidden")),
            )
                .into_response(),
        ));
    }
    let Some(peer_ip) = req.extensions().get::<PeerAddr>().map(|p| p.0.ip()) else {
        return Err(Box::new(
            ApiError::Local(LocalErrorCode::Forbidden).into_response(),
        ));
    };
    let local_ip = req.extensions().get::<LocalAddr>().map(|a| a.0.ip());
    let client_ip =
        effective_ip_for_unconfigured_check(req.headers(), peer_ip, local_ip, auth.trust_proxy);
    if !is_local_client_ip(client_ip, local_ip) {
        return Err(Box::new(
            ApiError::Local(LocalErrorCode::Forbidden).into_response(),
        ));
    }
    Ok(AuthOutcome {
        with_cors: false,
        owner_verified: true,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::cors::ACCESS_CONTROL_ALLOW_PRIVATE_NETWORK;
    use super::*;
    use axum::http::header::{ACCESS_CONTROL_ALLOW_ORIGIN, COOKIE, WWW_AUTHENTICATE};
    use std::net::SocketAddr;

    fn make_req(
        method: Method,
        uri: &str,
        peer: &str,
        headers: Vec<(&str, &str)>,
    ) -> Request<Body> {
        let mut builder = Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            builder = builder.header(k, v);
        }
        let mut req = builder.body(Body::empty()).unwrap();
        let addr: SocketAddr = peer.parse().unwrap();
        req.extensions_mut().insert(PeerAddr(addr));
        req
    }

    #[test]
    fn v1_surface_gets_cors_and_pna_and_unknown_paths_pass_through_without_cors() {
        let sessions = OwnerSessions::new();
        let auth = AuthConfig {
            password: "secret".into(),
            ..AuthConfig::default()
        };
        let preflight = make_req(
            Method::OPTIONS,
            "/api/v1/resolve",
            "203.0.113.5:5000",
            vec![("Origin", "https://viewer.example")],
        );
        let resp = enforce_auth_and_cors(&preflight, &auth, &sessions).unwrap_err();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            resp.headers()
                .get(ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("*")
        );
        assert_eq!(
            resp.headers()
                .get(&ACCESS_CONTROL_ALLOW_PRIVATE_NETWORK)
                .and_then(|v| v.to_str().ok()),
            Some("true")
        );

        let v1_get = make_req(Method::GET, "/api/v1/health", "203.0.113.5:5000", vec![]);
        assert_eq!(
            enforce_auth_and_cors(&v1_get, &auth, &sessions).ok(),
            Some(AuthOutcome {
                with_cors: true,
                owner_verified: false,
            })
        );

        for legacy in ["/echo", "/torrents", "/stream", "/gst/abc/master.m3u8"] {
            let req = make_req(Method::GET, legacy, "203.0.113.5:5000", vec![]);
            assert_eq!(
                enforce_auth_and_cors(&req, &auth, &sessions).ok(),
                Some(AuthOutcome {
                    with_cors: false,
                    owner_verified: false,
                }),
                "{legacy}"
            );
        }
    }

    #[test]
    fn password_mode_owner_surface_is_same_origin_and_cookie_only() {
        let sessions = OwnerSessions::new();
        let tok = sessions.create_session(crate::v1::now_ms());
        let auth = AuthConfig {
            password: "secret".into(),
            ..AuthConfig::default()
        };

        let cross = make_req(
            Method::GET,
            "/api/local/status",
            "127.0.0.1:5000",
            vec![
                ("Host", "127.0.0.1:8090"),
                ("Origin", "https://evil.example"),
            ],
        );
        let err = enforce_auth_and_cors(&cross, &auth, &sessions).unwrap_err();
        assert_eq!(err.status(), StatusCode::FORBIDDEN);
        assert!(!err.headers().contains_key(ACCESS_CONTROL_ALLOW_ORIGIN));

        let unauth = make_req(Method::GET, "/api/local/status", "127.0.0.1:5000", vec![]);
        let err = enforce_auth_and_cors(&unauth, &auth, &sessions).unwrap_err();
        assert_eq!(err.status(), StatusCode::UNAUTHORIZED);
        assert!(!err.headers().contains_key(WWW_AUTHENTICATE));
        assert!(!err.headers().contains_key(ACCESS_CONTROL_ALLOW_ORIGIN));

        let state_req = make_req(Method::GET, "/api/local/state", "127.0.0.1:5000", vec![]);
        assert_eq!(
            enforce_auth_and_cors(&state_req, &auth, &sessions).ok(),
            Some(AuthOutcome {
                with_cors: false,
                owner_verified: false,
            })
        );

        let cookie_val = format!("{}={tok}", session::SESSION_COOKIE);
        let authed = make_req(
            Method::GET,
            "/api/local/status",
            "127.0.0.1:5000",
            vec![(COOKIE.as_str(), &cookie_val)],
        );
        assert_eq!(
            enforce_auth_and_cors(&authed, &auth, &sessions).ok(),
            Some(AuthOutcome {
                with_cors: false,
                owner_verified: true,
            })
        );

        let encoded = make_req(
            Method::GET,
            "/%61pi/local/status",
            "127.0.0.1:5000",
            vec![
                ("Host", "127.0.0.1:8090"),
                ("Origin", "https://evil.example"),
            ],
        );
        assert_eq!(
            enforce_auth_and_cors(&encoded, &auth, &sessions)
                .unwrap_err()
                .status(),
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn passwordless_owner_surface_checks_host_and_lan_peer() {
        let sessions = OwnerSessions::new();
        let auth = AuthConfig {
            owner_hosts: Arc::new(OwnerHosts {
                node_suffix: Some("abc123.d.bitlumen.org".into()),
                machine_names: vec!["nas".into(), "nas.local".into()],
            }),
            ..AuthConfig::default()
        };

        let rebound = make_req(
            Method::GET,
            "/api/local/status",
            "192.168.1.20:5000",
            vec![("Host", "evil.example:8090")],
        );
        assert_eq!(
            enforce_auth_and_cors(&rebound, &auth, &sessions)
                .unwrap_err()
                .status(),
            StatusCode::MISDIRECTED_REQUEST
        );

        let wan = make_req(
            Method::GET,
            "/api/local/status",
            "203.0.113.5:5000",
            vec![("Host", "nas.local:8090")],
        );
        assert_eq!(
            enforce_auth_and_cors(&wan, &auth, &sessions)
                .unwrap_err()
                .status(),
            StatusCode::FORBIDDEN
        );

        let lan = make_req(
            Method::GET,
            "/api/local/status",
            "192.168.1.20:5000",
            vec![("Host", "nas.local:8090")],
        );
        assert_eq!(
            enforce_auth_and_cors(&lan, &auth, &sessions).ok(),
            Some(AuthOutcome {
                with_cors: false,
                owner_verified: true,
            })
        );
    }

    #[test]
    fn pwa_manifest_and_icon_stay_same_origin_without_cors_or_pna() {
        let sessions = OwnerSessions::new();
        let auth = AuthConfig {
            password: "secret".into(),
            ..AuthConfig::default()
        };
        for path in ["/manifest.webmanifest", "/icon-192.png"] {
            let cross = make_req(
                Method::GET,
                path,
                "203.0.113.5:5000",
                vec![
                    ("Host", "srv.example:8090"),
                    ("Origin", "https://evil.example"),
                ],
            );
            assert_eq!(
                enforce_auth_and_cors(&cross, &auth, &sessions)
                    .unwrap_err()
                    .status(),
                StatusCode::FORBIDDEN,
                "{path} must reject cross-origin"
            );
            let same = make_req(
                Method::GET,
                path,
                "203.0.113.5:5000",
                vec![("Host", "srv.example:8090")],
            );
            let outcome = enforce_auth_and_cors(&same, &auth, &sessions).unwrap();
            assert!(!outcome.with_cors, "{path} must not emit CORS/PNA");
        }
    }
}

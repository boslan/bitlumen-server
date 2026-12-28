#![forbid(unsafe_code)]

use axum::http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    ACCESS_CONTROL_EXPOSE_HEADERS, ACCESS_CONTROL_MAX_AGE, HOST, ORIGIN,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Uri};
use percent_encoding::percent_decode;

use crate::types::InfoHash;

pub(crate) static ACCESS_CONTROL_ALLOW_PRIVATE_NETWORK: HeaderName =
    HeaderName::from_static("access-control-allow-private-network");

pub(crate) fn apply_viewer_cors_headers(headers: &mut HeaderMap) {
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    headers.insert(
        ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, HEAD, POST, PUT, DELETE, OPTIONS"),
    );
    headers.insert(
        ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static(
            "Authorization, Content-Type, Range, If-Range, If-None-Match, If-Modified-Since, If-Unmodified-Since, X-Requested-With",
        ),
    );
    headers.insert(
        ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static(
            "Content-Length, Content-Range, Accept-Ranges, Last-Modified, ETag, X-Stream-Status, Retry-After",
        ),
    );
    headers.insert(
        ACCESS_CONTROL_ALLOW_PRIVATE_NETWORK.clone(),
        HeaderValue::from_static("true"),
    );
    headers.insert(ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("86400"));
}

pub(super) fn decode_request_path(raw_path: &str) -> Option<String> {
    let bytes = raw_path.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit()
            {
                return None;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    percent_decode(bytes)
        .decode_utf8()
        .ok()
        .map(|s| s.into_owned())
}

pub(super) fn is_owner_surface_path(decoded_path: &str) -> bool {
    matches!(
        decoded_path,
        "/" | "/index.html"
            | "/ui.css"
            | "/ui-strings.js"
            | "/ui-devices.js"
            | "/ui-releases.js"
            | "/ui-views.js"
            | "/ui-server.js"
            | "/ui-auth.js"
            | "/ui.js"
            | "/manifest.webmanifest"
            | "/icon-192.png"
    ) || decoded_path.starts_with("/api/local/")
}

pub(super) fn is_local_protected_path(decoded_path: &str) -> bool {
    decoded_path.starts_with("/api/local/")
        && !matches!(
            decoded_path,
            "/api/local/state" | "/api/local/login" | "/api/local/logout"
        )
}

pub(super) fn is_same_origin_header(headers: &HeaderMap, uri: &Uri) -> bool {
    let Some(origin_val) = headers.get(ORIGIN) else {
        return true;
    };
    let Ok(origin) = origin_val.to_str() else {
        return false;
    };
    let host = headers
        .get(HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| uri.authority().map(|a| a.as_str()));
    let Some(host) = host.filter(|h| !h.is_empty()) else {
        return false;
    };
    origin == format!("http://{host}") || origin == format!("https://{host}")
}

pub(crate) fn normalize_info_hash(raw: &str) -> Option<String> {
    InfoHash::parse_exact(raw).map(|h| h.as_hex())
}

pub(crate) fn extract_info_hash(link_or_hash: &str) -> Option<String> {
    InfoHash::parse_from_link(link_or_hash).map(|h| h.as_hex())
}

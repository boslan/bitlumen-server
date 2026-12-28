#![forbid(unsafe_code)]

mod api;
pub(crate) mod local_auth;
pub(crate) mod local_tasks;
mod network;

use axum::extract::{Extension, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};

use crate::mux::IsTls;
use crate::OwnerUiState;
pub(crate) use api::{handle_api_config_post, handle_api_status};
pub(crate) use network::resolve_effective_network;

pub(crate) const OWNER_UI_CSP: &str =
    "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; frame-ancestors 'none'";

const OWNER_HTML: &str = include_str!("index.html");
const OWNER_CSS: &str = include_str!("ui.css");
const OWNER_STRINGS_JS: &str = include_str!("strings.js");
const OWNER_DEVICES_JS: &str = include_str!("devices.js");
const OWNER_RELEASES_JS: &str = include_str!("releases.js");
const OWNER_VIEWS_JS: &str = include_str!("views.js");
const OWNER_SERVER_JS: &str = include_str!("server.js");
const OWNER_AUTH_JS: &str = include_str!("auth.js");
const OWNER_JS: &str = include_str!("ui.js");
const OWNER_MANIFEST: &str = include_str!("manifest.webmanifest");
const OWNER_ICON_192: &[u8] = include_bytes!("icon-192.png");

fn with_csp(content_type: &'static str, body: &'static str) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
            (
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(OWNER_UI_CSP),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        body,
    )
        .into_response()
}

fn canonical_https_redirect(
    st: &OwnerUiState,
    is_tls: bool,
    headers: &HeaderMap,
    uri: &Uri,
) -> Option<HeaderValue> {
    if is_tls || crate::v1::is_https_request(headers, is_tls) || st.cfg.trust_proxy {
        return None;
    }
    let settings = st.db.cached_settings();
    if resolve_effective_network(&st.cfg, &settings).mode != "coordinator" {
        return None;
    }
    if !st.resolver.has_cert() {
        return None;
    }
    let (node_id, direct_domain) = {
        let info = st.tls_info.borrow();
        let nid = info.node_id.as_deref()?.trim();
        let dom = info.direct_domain.as_deref()?.trim();
        if nid.is_empty() || dom.is_empty() {
            return None;
        }
        (nid.to_string(), dom.to_string())
    };
    let (ip, req_port) = crate::auth::request_ip_and_port(headers, uri)?;
    if crate::net_guard::ip::is_non_global_ip(ip) {
        return None;
    }
    let host = crate::acme::direct_hostname(ip, &node_id, &direct_domain)?;
    let port = req_port.unwrap_or(80);
    let port_suffix = if port == 443 {
        String::new()
    } else {
        format!(":{port}")
    };
    let mut location = format!("https://{host}{port_suffix}/");
    if let Some(q) = uri.query().filter(|s| !s.is_empty()) {
        if q.bytes().any(|b| b <= 0x20 || b >= 0x7f) {
            return None;
        }
        location.push('?');
        location.push_str(q);
    }
    HeaderValue::from_str(&location).ok()
}

pub(crate) async fn handle_index_get(
    State(st): State<OwnerUiState>,
    is_tls: Option<Extension<IsTls>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let tls_active = is_tls.is_some_and(|Extension(v)| v.0);
    if let Some(location) = canonical_https_redirect(&st, tls_active, &headers, &uri) {
        return (
            StatusCode::TEMPORARY_REDIRECT,
            [
                (header::LOCATION, location),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            ],
        )
            .into_response();
    }
    with_csp("text/html; charset=utf-8", OWNER_HTML)
}

pub(crate) async fn handle_css_get() -> Response {
    with_csp("text/css; charset=utf-8", OWNER_CSS)
}

pub(crate) async fn handle_strings_js_get() -> Response {
    with_csp("application/javascript; charset=utf-8", OWNER_STRINGS_JS)
}

pub(crate) async fn handle_devices_js_get() -> Response {
    with_csp("application/javascript; charset=utf-8", OWNER_DEVICES_JS)
}

pub(crate) async fn handle_releases_js_get() -> Response {
    with_csp("application/javascript; charset=utf-8", OWNER_RELEASES_JS)
}

pub(crate) async fn handle_views_js_get() -> Response {
    with_csp("application/javascript; charset=utf-8", OWNER_VIEWS_JS)
}

pub(crate) async fn handle_server_js_get() -> Response {
    with_csp("application/javascript; charset=utf-8", OWNER_SERVER_JS)
}

pub(crate) async fn handle_auth_js_get() -> Response {
    with_csp("application/javascript; charset=utf-8", OWNER_AUTH_JS)
}

pub(crate) async fn handle_js_get() -> Response {
    with_csp("application/javascript; charset=utf-8", OWNER_JS)
}

pub(crate) async fn handle_manifest_get() -> Response {
    with_csp("application/manifest+json; charset=utf-8", OWNER_MANIFEST)
}

pub(crate) async fn handle_icon_192_get() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("image/png")),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
            (
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(OWNER_UI_CSP),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        OWNER_ICON_192,
    )
        .into_response()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::acme::TlsInfo;
    use crate::config::AppConfig;
    use crate::db::BitlumenDb;
    use crate::ffi::{Engine, EngineConfig};
    use crate::ram::RamPolicy;
    use crate::search::SearchService;
    use crate::tls::DynamicCertResolver;
    use std::sync::{Arc, RwLock};
    use tokio::sync::watch;

    fn make_cert_resolver(has_cert: bool) -> Arc<DynamicCertResolver> {
        let resolver = Arc::new(DynamicCertResolver::default());
        if has_cert {
            let ck = rcgen::generate_simple_self_signed(vec![
                "*.10s0qpt6owckg.d.bitlumen.org".to_string()
            ])
            .unwrap();
            resolver
                .update(Some(&crate::tls::TlsMaterial {
                    cert_pem: ck.cert.pem(),
                    key_pem: ck.key_pair.serialize_pem(),
                }))
                .unwrap();
        }
        resolver
    }

    async fn test_owner_state(
        dir: &std::path::Path,
        cfg: AppConfig,
        db: BitlumenDb,
        tls_info: TlsInfo,
    ) -> OwnerUiState {
        crate::config::install_ring_crypto_provider();
        let (_tx, rx) = watch::channel(tls_info);
        let (_stop_tx, stop_rx) = watch::channel(false);
        let resolver = make_cert_resolver(true);
        let peer_port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let engine = Engine::start(EngineConfig {
            data: Some(dir.to_string_lossy().into_owned()),
            mem_total_mb: Some(16),
            peer_port: Some(peer_port),
            restore_records: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
        let (ram, _ram_task) = crate::ram::spawn_ram_regulator(
            engine.clone(),
            RamPolicy::compute(false, Some(256), None),
            stop_rx.clone(),
        );
        let internal = crate::internal_stream::InternalStreamEndpoint::new(8090).unwrap();
        let net = crate::net_guard::NetGuard::new().unwrap();
        let torrents = crate::http_torrents::TorrentManager::new(engine.clone(), db.clone(), net);
        let decoder = crate::decoder::MediaDecoder::with_ffmpeg_dir(
            db.clone(),
            torrents,
            internal,
            (dir.join("tmp"), None),
        );
        OwnerUiState {
            cfg,
            db,
            engine,
            decoder,
            resolver,
            search: SearchService::new(),
            candidate_urls: Arc::new(RwLock::new(Vec::new())),
            tls_info: rx,
            owner_sessions: Arc::new(crate::auth::OwnerSessions::new()),
            shutdown_rx: stop_rx,
            v1: Arc::new(crate::v1::V1State::new(vec![0u8; 32])),
            ram,
            local_port: 8090,
        }
    }

    fn req_headers(host: &str, extra: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, HeaderValue::from_str(host).unwrap());
        for (k, v) in extra {
            h.insert(
                header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    fn assert_redirect_targets(st: &OwnerUiState) {
        let cases = [
            (
                "203.0.113.10:8090",
                "/",
                "https://1kbq70q.10s0qpt6owckg.d.bitlumen.org:8090/",
            ),
            (
                "203.0.113.10:443",
                "/?code=12-34",
                "https://1kbq70q.10s0qpt6owckg.d.bitlumen.org/?code=12-34",
            ),
            (
                "203.0.113.10",
                "/",
                "https://1kbq70q.10s0qpt6owckg.d.bitlumen.org:80/",
            ),
            (
                "[2606:4700:4700::1111]:8090",
                "/",
                "https://2606-4700-4700--1111.10s0qpt6owckg.d.bitlumen.org:8090/",
            ),
            (
                "[::ffff:203.0.113.10]:8090",
                "/",
                "https://1kbq70q.10s0qpt6owckg.d.bitlumen.org:8090/",
            ),
        ];
        for (host, uri, expected) in cases {
            let loc =
                canonical_https_redirect(st, false, &req_headers(host, &[]), &uri.parse().unwrap())
                    .unwrap();
            assert_eq!(loc, expected, "{host}{uri}");
        }
    }

    fn assert_redirect_blocks(st: &OwnerUiState, db: &BitlumenDb) {
        let uri: Uri = "/".parse().unwrap();
        for private in [
            "192.168.1.10:8090",
            "10.8.0.1:8090",
            "127.0.0.1:8090",
            "100.64.0.1:8090",
            "[fd00::1]:8090",
        ] {
            let h = req_headers(private, &[]);
            assert_eq!(canonical_https_redirect(st, false, &h, &uri), None);
        }
        let spoof_http = req_headers("203.0.113.10:8090", &[("x-forwarded-proto", "http")]);
        let fwd_https = req_headers("203.0.113.10:8090", &[("x-forwarded-proto", "https")]);
        let pub_h = req_headers("203.0.113.10:8090", &[]);
        assert_eq!(canonical_https_redirect(st, true, &spoof_http, &uri), None);
        assert_eq!(canonical_https_redirect(st, false, &fwd_https, &uri), None);
        let mut st_proxy = st.clone();
        st_proxy.cfg.trust_proxy = true;
        assert_eq!(
            canonical_https_redirect(&st_proxy, false, &pub_h, &uri),
            None
        );
        let mut st_nocert = st.clone();
        st_nocert.resolver = make_cert_resolver(false);
        assert_eq!(
            canonical_https_redirect(&st_nocert, false, &pub_h, &uri),
            None
        );
        for mode in ["custom", "ip"] {
            db.patch_settings(&serde_json::json!({ "networkMode": mode }))
                .unwrap();
            assert_eq!(canonical_https_redirect(st, false, &pub_h, &uri), None);
        }
    }

    #[tokio::test]
    async fn canonical_https_redirect_gates_strictly_on_global_ip_and_mode() {
        let db = BitlumenDb::open_in_memory().unwrap();
        let tls = TlsInfo {
            node_id: Some("10s0qpt6owckg".to_string()),
            direct_domain: Some("d.bitlumen.org".to_string()),
            has_cert: true,
            ..Default::default()
        };
        let dir = std::env::temp_dir().join(format!(
            "bl-redir-{}-{}",
            std::process::id(),
            crate::v1::now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let st = test_owner_state(&dir, AppConfig::default(), db.clone(), tls).await;
        assert_redirect_targets(&st);
        assert_redirect_blocks(&st, &db);
        let engine = st.engine.clone();
        drop(st);
        let _ = engine.shutdown(std::time::Duration::from_secs(3)).await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}

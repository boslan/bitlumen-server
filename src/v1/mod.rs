#![forbid(unsafe_code)]

pub(crate) mod device;
mod device_state;
pub(crate) mod diag;
mod disc_copy;
mod enrich;
mod episode_parse;
mod episode_pick;
mod hit_filter;
pub(crate) mod local_devices;
mod match_kept;
pub(crate) mod media;
pub(crate) mod request_store;
pub(crate) mod requests;
pub(crate) mod resolve;
pub(crate) mod resolve_hls;
mod resolve_indexer;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{Extension, State};
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;
use sha2::{Digest, Sha256};
use source_protocol::wire::{HealthResponse, MeAccess, MeResponse, MeUser, PROTOCOL_VERSION};

use crate::config::{AppConfig, BITLUMEN_VERSION};
use crate::db::v1::V1DeviceAuthRow;
use crate::db::BitlumenDb;
use crate::decoder::MediaDecoder;
use crate::error::ApiError;
use crate::http_torrents::TorrentManager;
use crate::mux::PeerAddr;
use crate::net_guard::NetGuard;
use crate::search::SearchService;
use crate::AppState;

use self::device_state::{derive_health_reach, DeviceAuthCache, DeviceWaitLimiter};

const LAST_SEEN_TOUCH_INTERVAL_MS: i64 = 120_000;
const MAX_PENDING_MAGNETS: usize = 512;

pub(crate) struct V1State {
    pub(crate) stream_secret: Vec<u8>,
    pub(super) auth_cache: DeviceAuthCache,
    pub(super) wait_limiter: DeviceWaitLimiter,
    pub(crate) requests: Arc<request_store::RequestStore>,
    pending_magnets: Mutex<PendingMagnetCache>,
}

struct PendingMagnetCache {
    map: HashMap<String, String>,
    order: VecDeque<String>,
}

impl PendingMagnetCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn insert(&mut self, hash: String, link: String) {
        if self.map.contains_key(&hash) {
            self.order.retain(|h| h != &hash);
        } else if self.map.len() >= MAX_PENDING_MAGNETS {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            }
        }
        self.order.push_back(hash.clone());
        self.map.insert(hash, link);
    }

    fn get(&self, hash: &str) -> Option<String> {
        self.map.get(hash).cloned()
    }
}

impl V1State {
    pub(crate) fn new(stream_secret: Vec<u8>) -> Self {
        Self {
            stream_secret,
            auth_cache: DeviceAuthCache::new(),
            wait_limiter: DeviceWaitLimiter::new(),
            requests: request_store::new_request_store(),
            pending_magnets: Mutex::new(PendingMagnetCache::new()),
        }
    }

    pub(crate) fn close_device_waits(&self) {
        self.wait_limiter.close_waits();
        self.requests.bump();
    }

    pub(crate) fn notify_decision(&self) {
        self.wait_limiter.notify_decision();
    }

    pub(crate) fn subscribe_decisions(&self) -> tokio::sync::watch::Receiver<u64> {
        self.wait_limiter.subscribe_decisions()
    }

    pub(super) fn invalidate_auth_cache(&self) {
        self.auth_cache.invalidate_all();
    }

    pub(crate) fn remember_magnet(&self, hash: &str, link: &str) {
        if link.trim().is_empty() {
            return;
        }
        if let Ok(mut cache) = self.pending_magnets.lock() {
            cache.insert(hash.to_ascii_lowercase(), link.trim().to_string());
        }
    }

    pub(crate) fn get_magnet(&self, hash: &str) -> Option<String> {
        self.pending_magnets
            .lock()
            .ok()
            .and_then(|cache| cache.get(&hash.to_ascii_lowercase()))
    }
}

#[derive(Clone)]
pub(crate) struct V1RouteState {
    pub(crate) cfg: AppConfig,
    pub(crate) db: BitlumenDb,
    pub(crate) engine: crate::ffi::Engine,
    pub(crate) torrents: TorrentManager,
    pub(crate) search: SearchService,
    pub(crate) decoder: MediaDecoder,
    pub(crate) net: NetGuard,
    pub(crate) ram: crate::ram::RamRegulatorHandle,
    pub(crate) local_port: u16,
    pub(crate) v1: Arc<V1State>,
}

impl axum::extract::FromRef<Arc<AppState>> for V1RouteState {
    fn from_ref(st: &Arc<AppState>) -> Self {
        Self {
            cfg: st.cfg.clone(),
            db: st.db.clone(),
            engine: st.engine.clone(),
            torrents: st.torrents.clone(),
            search: st.search.clone(),
            decoder: st.decoder.clone(),
            net: st.net.clone(),
            ram: st.ram.clone(),
            local_port: st.local_port,
            v1: st.v1.clone(),
        }
    }
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

pub(crate) fn hash_token(raw: &str) -> String {
    let digest = Sha256::digest(raw.as_bytes());
    hex::encode(digest)
}

pub(crate) fn extract_bearer_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, rest) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let tok = rest.trim();
    (!tok.is_empty()).then(|| tok.to_string())
}

pub(crate) fn is_https_request(headers: &HeaderMap, is_tls: bool) -> bool {
    match headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
    {
        Some(p) if p.eq_ignore_ascii_case("https") => true,
        Some(p) if p.eq_ignore_ascii_case("http") => false,
        _ => is_tls,
    }
}

pub(crate) fn request_base_url(
    headers: &HeaderMap,
    uri: &Uri,
    is_tls: bool,
    local_port: u16,
) -> String {
    let proto = if is_https_request(headers, is_tls) {
        "https"
    } else {
        "http"
    };
    let host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            uri.authority()
                .map(|a| a.as_str())
                .filter(|s| !s.is_empty())
        });
    match host {
        Some(h) => format!("{proto}://{h}"),
        None => format!("http://127.0.0.1:{local_port}"),
    }
}

pub(crate) async fn require_v1_device(
    st: &V1RouteState,
    headers: &HeaderMap,
    peer: Option<PeerAddr>,
) -> Result<V1DeviceAuthRow, Box<Response>> {
    let Some(token) = extract_bearer_token(headers) else {
        return Err(Box::new(
            ApiError::Unauthorized("unauthorized").into_response(),
        ));
    };
    let token_hash = hash_token(&token);
    let dev = match st.v1.auth_cache.get(&token_hash) {
        Some(cached) => cached,
        None => {
            let lookup_hash = token_hash.clone();
            let found = st
                .db
                .run_blocking(move |db| db.find_v1_device_by_token_hash(&lookup_hash))
                .await
                .map_err(|_| Box::new(ApiError::Internal("internal_error").into_response()))?;
            let Some(row) = found else {
                return Err(Box::new(
                    ApiError::Unauthorized("unauthorized").into_response(),
                ));
            };
            if row.revoked_at.is_some() {
                return Err(Box::new(
                    ApiError::Unauthorized("device_revoked").into_response(),
                ));
            }
            st.v1.auth_cache.insert(token_hash.clone(), row.clone());
            row
        }
    };
    if dev.revoked_at.is_some() {
        st.v1.auth_cache.invalidate_token(&token_hash);
        return Err(Box::new(
            ApiError::Unauthorized("device_revoked").into_response(),
        ));
    }
    let now = now_ms();
    let ip = device_state::extract_client_ip(peer, headers, st.cfg.trust_proxy);
    let needs_touch = dev
        .last_seen_at
        .is_none_or(|prev| now.saturating_sub(prev) >= LAST_SEEN_TOUCH_INTERVAL_MS)
        || (ip.is_some() && dev.last_ip != ip);
    if needs_touch {
        st.v1
            .auth_cache
            .update_activity(&token_hash, now, ip.as_deref());
        let dev_id = dev.id.clone();
        let _ = st
            .db
            .run_blocking(move |db| db.touch_v1_device_activity(&dev_id, now, ip.as_deref()))
            .await;
    }
    Ok(dev)
}

const BITLUMEN_HEALTH_ICON: &str = "data:image/svg+xml,%3Csvg%20xmlns%3D%22http%3A%2F%2Fwww.w3.org%2F2000%2Fsvg%22%20viewBox%3D%220%200%2064%2064%22%20fill%3D%22none%22%3E%3Cdefs%3E%3ClinearGradient%20id%3D%22g%22%20x1%3D%2210%22%20y1%3D%229%22%20x2%3D%2254%22%20y2%3D%2250%22%20gradientUnits%3D%22userSpaceOnUse%22%3E%3Cstop%20offset%3D%220%22%20stop-color%3D%22%23F5E2B8%22%2F%3E%3Cstop%20offset%3D%220.55%22%20stop-color%3D%22%23D4AF63%22%2F%3E%3Cstop%20offset%3D%221%22%20stop-color%3D%22%239E7A36%22%2F%3E%3C%2FlinearGradient%3E%3Cmask%20id%3D%22m%22%3E%3Crect%20width%3D%2264%22%20height%3D%2264%22%20fill%3D%22%23fff%22%2F%3E%3Ccircle%20cx%3D%2232%22%20cy%3D%2218.25%22%20r%3D%223.5%22%20fill%3D%22%23000%22%2F%3E%3Ccircle%20cx%3D%2218.75%22%20cy%3D%2241.125%22%20r%3D%223.5%22%20fill%3D%22%23000%22%2F%3E%3Ccircle%20cx%3D%2245.25%22%20cy%3D%2241.125%22%20r%3D%223.5%22%20fill%3D%22%23000%22%2F%3E%3C%2Fmask%3E%3C%2Fdefs%3E%3Cg%20mask%3D%22url(%23m)%22%3E%3Cpolygon%20points%3D%2232%2C18.25%2018.75%2C41.125%2045.25%2C41.125%22%20fill%3D%22none%22%20stroke%3D%22url(%23g)%22%20stroke-width%3D%224.25%22%20stroke-linejoin%3D%22round%22%2F%3E%3Ccircle%20cx%3D%2232%22%20cy%3D%2218.25%22%20r%3D%229%22%20fill%3D%22url(%23g)%22%2F%3E%3Ccircle%20cx%3D%2218.75%22%20cy%3D%2241.125%22%20r%3D%229%22%20fill%3D%22url(%23g)%22%2F%3E%3Ccircle%20cx%3D%2245.25%22%20cy%3D%2241.125%22%20r%3D%229%22%20fill%3D%22url(%23g)%22%2F%3E%3C%2Fg%3E%3C%2Fsvg%3E";

pub(crate) async fn handle_v1_health(
    State(st): State<V1RouteState>,
    parts: axum::http::request::Parts,
) -> Json<HealthResponse> {
    let friendly = st.db.cached_settings().friendly_name.trim().to_string();
    let service = if friendly.is_empty() || friendly.eq_ignore_ascii_case("bitlumen") {
        "bitlumen".to_string()
    } else {
        friendly
    };
    let host_or_auth = parts
        .headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| parts.uri.authority().map(|a| a.as_str()));
    let reach = derive_health_reach(host_or_auth, &st.cfg.direct_domain);
    Json(HealthResponse {
        service,
        version: BITLUMEN_VERSION.to_string(),
        contract: PROTOCOL_VERSION.to_string(),
        reach: reach.to_string(),
        fetches: Some(true),
        seeks: Some(false),
        sid: Some(true),
        cancels: Some(true),
        tombstones: Some(true),
        notices: None,
        media_origins: None,
        label: None,
        kind: Some("stream".to_string()),
        library: Some(false),
        diagnostics: Some(true),
        note: None,
        icon: Some(BITLUMEN_HEALTH_ICON.to_string()),
    })
}

pub(crate) async fn handle_v1_me(
    State(st): State<V1RouteState>,
    peer: Option<Extension<PeerAddr>>,
    headers: HeaderMap,
) -> Response {
    let dev = match require_v1_device(&st, &headers, peer.map(|Extension(p)| p)).await {
        Ok(d) => d,
        Err(resp) => return *resp,
    };
    Json(MeResponse {
        user: MeUser {
            id: dev.id,
            label: dev.label,
        },
        access: MeAccess {
            status: "active".to_string(),
        },
        token: "active".to_string(),
    })
    .into_response()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OkResponse {
    pub(crate) ok: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_base_url_detects_direct_tls_and_http2_authority() {
        let headers = HeaderMap::new();
        let uri: Uri = "https://198-51-100-42.abc.d.bitlumen.org:8090/api/v1/device/code"
            .parse()
            .expect("valid uri");
        assert_eq!(
            request_base_url(&headers, &uri, true, 8090),
            "https://198-51-100-42.abc.d.bitlumen.org:8090"
        );
        assert!(is_https_request(&headers, true));
        assert!(!is_https_request(&headers, false));
    }
}

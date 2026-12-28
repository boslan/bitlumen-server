#![forbid(unsafe_code)]

use axum::extract::{Extension, State};
use axum::http::header::SET_COOKIE;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use source_protocol::net::{client_ip, network_of};

use crate::auth::{constant_time_eq, OwnerSessions};
use crate::error::{ApiError, LocalErrorCode};
use crate::mux::{IsTls, PeerAddr};
use crate::v1::{is_https_request, now_ms};
use crate::OwnerUiState;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LocalStateResponse {
    password_set: bool,
    signed_in: bool,
}

#[derive(Deserialize, Default)]
pub(crate) struct LoginBody {
    password: String,
}

fn net_key_of(peer: Option<PeerAddr>, headers: &HeaderMap, trust_proxy: bool) -> String {
    let Some(addr) = peer else {
        return "unknown".to_string();
    };
    let forwarded = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok());
    network_of(client_ip(addr.0.ip(), forwarded, trust_proxy))
}

pub(crate) async fn sync_settings_and_sessions(
    db: &crate::db::BitlumenDb,
    owner_sessions: &OwnerSessions,
    cfg_pass: Option<&str>,
) {
    if let Ok(Some((prev, next))) = db
        .run_blocking(|d| d.sync_settings_from_disk_if_changed())
        .await
    {
        if prev.effective_password(cfg_pass) != next.effective_password(cfg_pass)
            || prev.auth_password != next.auth_password
            || prev.auth_password_overridden != next.auth_password_overridden
            || prev.auth_password_rev != next.auth_password_rev
        {
            owner_sessions.clear_all();
        }
    }
}

pub(crate) async fn handle_local_state(
    State(st): State<OwnerUiState>,
    headers: HeaderMap,
) -> Response {
    sync_settings_and_sessions(&st.db, &st.owner_sessions, st.cfg.auth_password.as_deref()).await;
    let settings = st.db.cached_settings();
    let effective_pw = settings.effective_password(st.cfg.auth_password.as_deref());
    let password_set = !effective_pw.is_empty();
    let signed_in = !password_set || st.owner_sessions.verify_cookie(&headers, now_ms());
    Json(LocalStateResponse {
        password_set,
        signed_in,
    })
    .into_response()
}

pub(crate) async fn handle_local_login(
    State(st): State<OwnerUiState>,
    parts: axum::http::request::Parts,
    Json(body): Json<LoginBody>,
) -> Response {
    let now = now_ms();
    let peer = parts.extensions.get::<PeerAddr>().copied();
    let net_key = net_key_of(peer, &parts.headers, st.cfg.trust_proxy);
    if st.owner_sessions.is_login_limited(&net_key, now) {
        return ApiError::TooManyRequests {
            code: "too_many_requests",
            retry_after_sec: Some(60),
        }
        .into_response();
    }
    sync_settings_and_sessions(&st.db, &st.owner_sessions, st.cfg.auth_password.as_deref()).await;
    let settings = st.db.cached_settings();
    let effective_pw = settings.effective_password(st.cfg.auth_password.as_deref());
    if effective_pw.is_empty() {
        return Json(serde_json::json!({ "ok": true })).into_response();
    }
    if !constant_time_eq(&body.password, effective_pw) {
        st.owner_sessions.record_login_fail(&net_key, now);
        return ApiError::Local(LocalErrorCode::InvalidPassword).into_response();
    }
    let is_tls = parts.extensions.get::<IsTls>().is_some_and(|v| v.0);
    let secure = is_https_request(&parts.headers, is_tls);
    let token = st.owner_sessions.create_session(now);
    let mut resp = Json(serde_json::json!({ "ok": true })).into_response();
    resp.headers_mut()
        .insert(SET_COOKIE, OwnerSessions::set_cookie_header(&token, secure));
    resp
}

pub(crate) async fn handle_local_logout(
    State(st): State<OwnerUiState>,
    is_tls: Option<Extension<IsTls>>,
    headers: HeaderMap,
) -> Response {
    st.owner_sessions.revoke_cookie(&headers);
    let secure = is_https_request(&headers, is_tls.is_some_and(|Extension(v)| v.0));
    let mut resp = Json(serde_json::json!({ "ok": true })).into_response();
    resp.headers_mut()
        .insert(SET_COOKIE, OwnerSessions::clear_cookie_header(secure));
    resp
}

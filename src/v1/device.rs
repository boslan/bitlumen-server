#![forbid(unsafe_code)]

use std::time::{Duration, Instant};

use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use source_protocol::otp::{format_user_code, generate_short_numeric_code, generate_token_bytes};
use source_protocol::wire::{DeviceClaimResponse, DeviceCodeResponse, DeviceTokenResponse};

use crate::db::v1::{ClaimV1Device, InsertCodeError, NewV1Code, V1DeviceCodeRow};
use crate::error::ApiError;
use crate::mux::{IsTls, PeerAddr};

use super::device_state::{
    clean_device_key_hash, clean_kind, clean_label, clean_platform, client_net_key,
    extract_client_ip,
};
use super::{
    extract_bearer_token, hash_token, now_ms, request_base_url, require_v1_device, V1RouteState,
};

const CODE_TTL_SEC: u64 = 300;
const POLL_INTERVAL_SEC: u64 = 3;
const MAX_WAIT_SEC: u64 = 25;
const SHORT_CODE_RETRIES: usize = 5;

#[derive(Deserialize, Default)]
pub(crate) struct CodeBody {
    label: Option<String>,
    device_key: Option<String>,
    kind: Option<String>,
    platform: Option<String>,
}

fn too_many_requests() -> Response {
    ApiError::TooManyRequests {
        code: "too_many_requests",
        retry_after_sec: Some(60),
    }
    .into_response()
}

pub(crate) async fn handle_v1_device_code(
    State(st): State<V1RouteState>,
    parts: axum::http::request::Parts,
    body: Option<Json<CodeBody>>,
) -> Response {
    let now = now_ms();
    let peer = parts.extensions.get::<PeerAddr>().copied();
    let net_key = client_net_key(peer, &parts.headers, st.cfg.trust_proxy);
    if !st.v1.wait_limiter.allow_code_attempt(&net_key, now) {
        return too_many_requests();
    }
    let (raw_label, raw_device_key, raw_kind, raw_platform) = match body {
        Some(Json(b)) => (b.label, b.device_key, b.kind, b.platform),
        None => (None, None, None, None),
    };
    let label = clean_label(raw_label);
    let device_key_hash = clean_device_key_hash(raw_device_key.as_deref());
    let kind = clean_kind(raw_kind.as_deref());
    let platform = clean_platform(raw_platform.as_deref());
    let client_ip = extract_client_ip(peer, &parts.headers, st.cfg.trust_proxy);
    let device_code = generate_token_bytes::<24>();
    let expires_at = now.saturating_add(i64::try_from(CODE_TTL_SEC).unwrap_or(300) * 1000);

    let mut chosen_code = None;
    for _ in 0..SHORT_CODE_RETRIES {
        let raw_code = generate_short_numeric_code();
        let dc_clone = device_code.clone();
        let rc_clone = raw_code.clone();
        let lbl = label.clone();
        let dkh = device_key_hash.clone();
        let knd = kind.clone();
        let plt = platform.clone();
        let cip = client_ip.clone();
        let saved = st
            .db
            .run_blocking(move |db| {
                match db.insert_v1_device_code(&NewV1Code {
                    device_code: &dc_clone,
                    user_code: &rc_clone,
                    label: &lbl,
                    device_key_hash: dkh.as_deref(),
                    kind: knd.as_deref(),
                    platform: plt.as_deref(),
                    client_ip: cip.as_deref(),
                    expires_at,
                    created_at: now,
                }) {
                    Ok(()) => Ok(true),
                    Err(InsertCodeError::DuplicateUserCode) => Ok(false),
                    Err(InsertCodeError::Db(e)) => Err(e),
                }
            })
            .await;
        match saved {
            Ok(true) => {
                chosen_code = Some(raw_code);
                break;
            }
            Ok(false) => continue,
            Err(_) => {
                return ApiError::Internal("internal_error").into_response();
            }
        }
    }
    let Some(raw_code) = chosen_code else {
        return ApiError::ServiceUnavailable {
            code: "busy",
            retry_after_sec: 1,
        }
        .into_response();
    };
    st.v1.notify_decision();
    let formatted_code = format_user_code(&raw_code);
    let is_tls = parts.extensions.get::<IsTls>().is_some_and(|v| v.0);
    let base = request_base_url(&parts.headers, &parts.uri, is_tls, st.local_port);
    let encoded: String =
        percent_encoding::utf8_percent_encode(&formatted_code, percent_encoding::NON_ALPHANUMERIC)
            .to_string();
    Json(DeviceCodeResponse {
        device_code,
        user_code: formatted_code,
        verification_uri: format!("{base}/"),
        verification_uri_complete: format!("{base}/?code={encoded}"),
        expires_in: CODE_TTL_SEC,
        interval: POLL_INTERVAL_SEC,
    })
    .into_response()
}

#[derive(Deserialize, Default)]
pub(crate) struct TokenBody {
    device_code: Option<String>,
    wait: Option<u64>,
}

async fn consume_approved_token(st: &V1RouteState, dc: &str) -> Response {
    let dc_consume = dc.to_string();
    let consumed = st
        .db
        .run_blocking(move |db| db.consume_v1_issued_token(&dc_consume))
        .await;
    match consumed {
        Ok(Some((token, sync_token))) => {
            Json(DeviceTokenResponse { token, sync_token }).into_response()
        }
        Ok(None) => ApiError::bad_request("expired_token").into_response(),
        Err(_) => ApiError::Internal("internal_error").into_response(),
    }
}

async fn resolve_code_row(
    st: &V1RouteState,
    dc: &str,
    row: V1DeviceCodeRow,
    now: i64,
) -> Option<Response> {
    if now >= row.expires_at {
        let _ = st
            .db
            .run_blocking(move |db| db.purge_expired_v1_codes(now))
            .await;
        return Some(ApiError::bad_request("expired_token").into_response());
    }
    match row.status.as_str() {
        "denied" => Some(ApiError::bad_request("access_denied").into_response()),
        "approved" => Some(consume_approved_token(st, dc).await),
        _ => None,
    }
}

async fn wait_for_decision(
    st: &V1RouteState,
    dc: &str,
    initial_expires_at: i64,
    wait_sec: u64,
) -> Response {
    let mut rx = st.v1.wait_limiter.subscribe_decisions();
    let Some(_guard) = st.v1.wait_limiter.try_acquire_wait(dc) else {
        return ApiError::AuthorizationPending {
            interval: POLL_INTERVAL_SEC,
        }
        .into_response();
    };
    let remaining_ms = initial_expires_at.saturating_sub(now_ms()).max(0) as u64;
    let budget =
        Duration::from_secs(wait_sec.min(MAX_WAIT_SEC)).min(Duration::from_millis(remaining_ms));
    let deadline = Instant::now() + budget;

    loop {
        let dc_lookup = dc.to_string();
        let row = match st
            .db
            .run_blocking(move |db| db.find_v1_code_by_device_code(&dc_lookup))
            .await
        {
            Ok(Some(r)) => r,
            Ok(None) => return ApiError::bad_request("expired_token").into_response(),
            Err(_) => return ApiError::Internal("internal_error").into_response(),
        };
        if let Some(resp) = resolve_code_row(st, dc, row, now_ms()).await {
            return resp;
        }
        if st.v1.wait_limiter.is_closed() {
            return ApiError::AuthorizationPending {
                interval: POLL_INTERVAL_SEC,
            }
            .into_response();
        }
        let now_inst = Instant::now();
        if now_inst >= deadline {
            return ApiError::AuthorizationPending {
                interval: POLL_INTERVAL_SEC,
            }
            .into_response();
        }
        let sleep_dur = deadline.saturating_duration_since(now_inst);
        tokio::select! {
            changed = rx.changed() => {
                if changed.is_err() {
                    return ApiError::AuthorizationPending { interval: POLL_INTERVAL_SEC }.into_response();
                }
            }
            () = tokio::time::sleep(sleep_dur) => {
                return ApiError::AuthorizationPending { interval: POLL_INTERVAL_SEC }.into_response();
            }
        }
    }
}

pub(crate) async fn handle_v1_device_token(
    State(st): State<V1RouteState>,
    peer: Option<Extension<PeerAddr>>,
    headers: HeaderMap,
    body: Option<Json<TokenBody>>,
) -> Response {
    let now = now_ms();
    let net_key = client_net_key(peer.map(|Extension(p)| p), &headers, st.cfg.trust_proxy);
    if st.v1.wait_limiter.is_miss_rate_limited(&net_key, now) {
        return too_many_requests();
    }
    let (raw_code, wait_opt) = match body {
        Some(Json(b)) => (b.device_code.unwrap_or_default(), b.wait),
        None => (String::new(), None),
    };
    let dc = raw_code.trim().to_string();
    if dc.is_empty() {
        st.v1.wait_limiter.record_miss(&net_key, now);
        return ApiError::bad_request("expired_token").into_response();
    }
    let dc_lookup = dc.clone();
    let Ok(opt_row) = st
        .db
        .run_blocking(move |db| db.find_v1_code_by_device_code(&dc_lookup))
        .await
    else {
        return ApiError::Internal("internal_error").into_response();
    };
    let Some(row) = opt_row else {
        st.v1.wait_limiter.record_miss(&net_key, now);
        return ApiError::bad_request("expired_token").into_response();
    };
    if now >= row.expires_at {
        st.v1.wait_limiter.record_miss(&net_key, now);
        let _ = st
            .db
            .run_blocking(move |db| db.purge_expired_v1_codes(now))
            .await;
        return ApiError::bad_request("expired_token").into_response();
    }
    let expires_at = row.expires_at;
    if let Some(resp) = resolve_code_row(&st, &dc, row, now).await {
        return resp;
    }
    let wait_sec = wait_opt.unwrap_or(0).min(MAX_WAIT_SEC);
    if wait_sec == 0 {
        return ApiError::AuthorizationPending {
            interval: POLL_INTERVAL_SEC,
        }
        .into_response();
    }
    wait_for_decision(&st, &dc, expires_at, wait_sec).await
}

pub(crate) async fn handle_v1_device_revoke(
    State(st): State<V1RouteState>,
    headers: HeaderMap,
) -> Response {
    let dev = match require_v1_device(&st, &headers, None).await {
        Ok(d) => d,
        Err(resp) => return *resp,
    };
    let now = now_ms();
    let _ = st
        .db
        .run_blocking(move |db| db.revoke_v1_device(&dev.id, now))
        .await;
    st.v1.invalidate_auth_cache();
    StatusCode::NO_CONTENT.into_response()
}

pub(crate) async fn handle_v1_device_claim(
    State(st): State<V1RouteState>,
    peer: Option<Extension<PeerAddr>>,
    headers: HeaderMap,
    body: Option<Json<CodeBody>>,
) -> Response {
    let now = now_ms();
    let peer_addr = peer.map(|Extension(p)| p);
    let net_key = client_net_key(peer_addr, &headers, st.cfg.trust_proxy);
    if !st.v1.wait_limiter.allow_code_attempt(&net_key, now) {
        return too_many_requests();
    }
    let Some(sync_token) = extract_bearer_token(&headers) else {
        return ApiError::Unauthorized("unauthorized").into_response();
    };
    let (raw_label, raw_device_key, raw_kind, raw_platform) = match body {
        Some(Json(b)) => (b.label, b.device_key, b.kind, b.platform),
        None => (None, None, None, None),
    };
    let label = clean_label(raw_label);
    let device_key_hash = clean_device_key_hash(raw_device_key.as_deref());
    let kind = clean_kind(raw_kind.as_deref());
    let platform = clean_platform(raw_platform.as_deref());
    let client_ip = extract_client_ip(peer_addr, &headers, st.cfg.trust_proxy);
    let sync_token_hash = hash_token(&sync_token);
    let device_id = format!("dev-{}", generate_token_bytes::<12>());
    let raw_token = generate_token_bytes::<32>();
    let token_hash = hash_token(&raw_token);
    let claimed = st
        .db
        .run_blocking(move |db| {
            db.claim_v1_device_by_sync_token(&ClaimV1Device {
                sync_token_hash: &sync_token_hash,
                device_id: &device_id,
                token_hash: &token_hash,
                label: &label,
                device_key_hash: device_key_hash.as_deref(),
                kind: kind.as_deref(),
                platform: platform.as_deref(),
                client_ip: client_ip.as_deref(),
                now_ms: now,
            })
        })
        .await;
    match claimed {
        Ok(Some(_)) => {
            st.v1.invalidate_auth_cache();
            Json(DeviceClaimResponse { token: raw_token }).into_response()
        }
        Ok(None) => ApiError::Unauthorized("unauthorized").into_response(),
        Err(_) => ApiError::Internal("internal_error").into_response(),
    }
}

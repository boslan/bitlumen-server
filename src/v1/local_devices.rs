#![forbid(unsafe_code)]

use axum::extract::{Extension, State};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use source_protocol::otp::{format_user_code, generate_token_bytes, normalize_user_code};

use crate::auth::OwnerSurfaceVerified;
use crate::db::v1::{ApproveV1Code, V1DeviceGroupDto, V1DeviceSummaryDto};
use crate::error::{ApiError, LocalErrorCode};

use super::device_state::clean_optional_name;
use super::{hash_token, now_ms, OkResponse, V1RouteState};

const DEFAULT_INACTIVE_DAYS: u64 = 14;
const MS_PER_DAY: i64 = 86_400_000;

fn require_owner_verified(
    verified: Option<Extension<OwnerSurfaceVerified>>,
) -> Result<(), Box<Response>> {
    if matches!(verified, Some(Extension(OwnerSurfaceVerified(true)))) {
        Ok(())
    } else {
        Err(Box::new(
            ApiError::Local(LocalErrorCode::Forbidden).into_response(),
        ))
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocalDevicesResponse {
    server_now: i64,
    inactive_days: u64,
    pending: Vec<LocalPendingDto>,
    devices: Vec<V1DeviceSummaryDto>,
    groups: Vec<V1DeviceGroupDto>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LocalPendingDto {
    user_code: String,
    formatted_code: String,
    label: String,
    kind: Option<String>,
    platform: Option<String>,
    last_ip: Option<String>,
    is_lan: Option<bool>,
    device_key_tag: Option<String>,
    expires_at: i64,
    created_at: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RevokeCountResponse {
    ok: bool,
    revoked: usize,
}

pub(crate) async fn handle_v1_local_devices_get(
    State(st): State<V1RouteState>,
    verified: Option<Extension<OwnerSurfaceVerified>>,
) -> Response {
    if let Err(resp) = require_owner_verified(verified) {
        return *resp;
    }
    let now = now_ms();
    let res = st
        .db
        .run_blocking(move |db| {
            let pending = db.list_pending_v1_codes(now)?;
            let (devices, groups) = db.list_v1_devices_and_groups()?;
            Ok((pending, devices, groups))
        })
        .await;
    let Ok((pending_rows, devices, groups)) = res else {
        return ApiError::Local(LocalErrorCode::Internal).into_response();
    };
    let pending = pending_rows
        .into_iter()
        .map(|p| LocalPendingDto {
            formatted_code: format_user_code(&p.user_code),
            user_code: p.user_code,
            label: p.label,
            kind: p.kind,
            platform: p.platform,
            last_ip: p.last_ip,
            is_lan: p.is_lan,
            device_key_tag: p.device_key_tag,
            expires_at: p.expires_at,
            created_at: p.created_at,
        })
        .collect();
    Json(LocalDevicesResponse {
        server_now: now,
        inactive_days: DEFAULT_INACTIVE_DAYS,
        pending,
        devices,
        groups,
    })
    .into_response()
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocalCodeActionBody {
    user_code: Option<String>,
    code: Option<String>,
    group_name: Option<String>,
}

pub(crate) async fn handle_v1_local_approve(
    State(st): State<V1RouteState>,
    verified: Option<Extension<OwnerSurfaceVerified>>,
    Json(body): Json<LocalCodeActionBody>,
) -> Response {
    if let Err(resp) = require_owner_verified(verified) {
        return *resp;
    }
    let normalized = normalize_user_code(
        body.user_code
            .as_deref()
            .or(body.code.as_deref())
            .unwrap_or(""),
    );
    if normalized.is_empty() {
        return ApiError::Local(LocalErrorCode::BadField("code")).into_response();
    }
    let now = now_ms();
    let device_id = format!("dev-{}", generate_token_bytes::<12>());
    let raw_token = generate_token_bytes::<32>();
    let token_hash = hash_token(&raw_token);
    let sync_token_id = format!("sync-{}", generate_token_bytes::<12>());
    let raw_sync_token = generate_token_bytes::<32>();
    let sync_token_hash = hash_token(&raw_sync_token);
    let group_name = clean_optional_name(body.group_name.as_deref());
    let ok = st
        .db
        .run_blocking(move |db| {
            db.approve_v1_device_code(&ApproveV1Code {
                user_code: &normalized,
                device_id: &device_id,
                token_hash: &token_hash,
                raw_token: &raw_token,
                sync_token_id: &sync_token_id,
                sync_token_hash: &sync_token_hash,
                raw_sync_token: &raw_sync_token,
                group_name: group_name.as_deref(),
                now_ms: now,
            })
        })
        .await;
    match ok {
        Ok(true) => {
            st.v1.invalidate_auth_cache();
            st.v1.notify_decision();
            Json(OkResponse { ok: true }).into_response()
        }
        Ok(false) => ApiError::Local(LocalErrorCode::CodeNotFound).into_response(),
        Err(_) => ApiError::Local(LocalErrorCode::Internal).into_response(),
    }
}

pub(crate) async fn handle_v1_local_deny(
    State(st): State<V1RouteState>,
    verified: Option<Extension<OwnerSurfaceVerified>>,
    Json(body): Json<LocalCodeActionBody>,
) -> Response {
    if let Err(resp) = require_owner_verified(verified) {
        return *resp;
    }
    let normalized = normalize_user_code(
        body.user_code
            .as_deref()
            .or(body.code.as_deref())
            .unwrap_or(""),
    );
    if normalized.is_empty() {
        return ApiError::Local(LocalErrorCode::BadField("code")).into_response();
    }
    let now = now_ms();
    let ok = st
        .db
        .run_blocking(move |db| db.deny_v1_device_code(&normalized, now))
        .await;
    match ok {
        Ok(true) => {
            st.v1.invalidate_auth_cache();
            st.v1.notify_decision();
            Json(OkResponse { ok: true }).into_response()
        }
        Ok(false) => ApiError::Local(LocalErrorCode::CodeNotFound).into_response(),
        Err(_) => ApiError::Local(LocalErrorCode::Internal).into_response(),
    }
}

#[derive(Deserialize, Default)]
pub(crate) struct LocalRevokeBody {
    id: Option<String>,
}

pub(crate) async fn handle_v1_local_revoke(
    State(st): State<V1RouteState>,
    verified: Option<Extension<OwnerSurfaceVerified>>,
    Json(body): Json<LocalRevokeBody>,
) -> Response {
    if let Err(resp) = require_owner_verified(verified) {
        return *resp;
    }
    let id = body.id.unwrap_or_default().trim().to_string();
    if id.is_empty() {
        return ApiError::Local(LocalErrorCode::BadField("id")).into_response();
    }
    let now = now_ms();
    let ok = st
        .db
        .run_blocking(move |db| db.revoke_v1_device_and_sync_tokens(&id, now))
        .await;
    match ok {
        Ok(true) => {
            st.v1.invalidate_auth_cache();
            Json(OkResponse { ok: true }).into_response()
        }
        Ok(false) => ApiError::Local(LocalErrorCode::DeviceNotFound).into_response(),
        Err(_) => ApiError::Local(LocalErrorCode::Internal).into_response(),
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocalGroupRenameBody {
    group_id: Option<String>,
    name: Option<String>,
}

pub(crate) async fn handle_v1_local_group_rename(
    State(st): State<V1RouteState>,
    verified: Option<Extension<OwnerSurfaceVerified>>,
    Json(body): Json<LocalGroupRenameBody>,
) -> Response {
    if let Err(resp) = require_owner_verified(verified) {
        return *resp;
    }
    let group_id = body.group_id.unwrap_or_default().trim().to_string();
    if group_id.is_empty() {
        return ApiError::Local(LocalErrorCode::BadField("groupId")).into_response();
    }
    let name = clean_optional_name(body.name.as_deref());
    let ok = st
        .db
        .run_blocking(move |db| db.rename_v1_group(&group_id, name.as_deref()))
        .await;
    match ok {
        Ok(true) => Json(OkResponse { ok: true }).into_response(),
        Ok(false) => ApiError::Local(LocalErrorCode::GroupNotFound).into_response(),
        Err(_) => ApiError::Local(LocalErrorCode::Internal).into_response(),
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocalGroupRevokeBody {
    group_id: Option<String>,
}

pub(crate) async fn handle_v1_local_group_revoke(
    State(st): State<V1RouteState>,
    verified: Option<Extension<OwnerSurfaceVerified>>,
    Json(body): Json<LocalGroupRevokeBody>,
) -> Response {
    if let Err(resp) = require_owner_verified(verified) {
        return *resp;
    }
    let group_id = body.group_id.unwrap_or_default().trim().to_string();
    if group_id.is_empty() {
        return ApiError::Local(LocalErrorCode::BadField("groupId")).into_response();
    }
    let now = now_ms();
    let res = st
        .db
        .run_blocking(move |db| db.revoke_v1_group(&group_id, now))
        .await;
    match res {
        Ok(0) => ApiError::Local(LocalErrorCode::GroupNotFound).into_response(),
        Ok(revoked) => {
            st.v1.invalidate_auth_cache();
            Json(RevokeCountResponse { ok: true, revoked }).into_response()
        }
        Err(_) => ApiError::Local(LocalErrorCode::Internal).into_response(),
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocalPruneBody {
    older_than_days: Option<u64>,
}

pub(crate) async fn handle_v1_local_devices_prune(
    State(st): State<V1RouteState>,
    verified: Option<Extension<OwnerSurfaceVerified>>,
    body: Option<Json<LocalPruneBody>>,
) -> Response {
    if let Err(resp) = require_owner_verified(verified) {
        return *resp;
    }
    let days = body
        .and_then(|b| b.0.older_than_days)
        .unwrap_or(DEFAULT_INACTIVE_DAYS)
        .clamp(1, 365);
    let now = now_ms();
    let cutoff = now.saturating_sub(i64::try_from(days).unwrap_or(14) * MS_PER_DAY);
    let res = st
        .db
        .run_blocking(move |db| db.revoke_v1_inactive_devices(cutoff, now))
        .await;
    match res {
        Ok(revoked) => {
            st.v1.invalidate_auth_cache();
            Json(RevokeCountResponse { ok: true, revoked }).into_response()
        }
        Err(_) => ApiError::Local(LocalErrorCode::Internal).into_response(),
    }
}

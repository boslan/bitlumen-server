use axum::extract::{Extension, State};
use axum::http::header::SET_COOKIE;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;
use serde_json::{Map, Value};
use url::Url;

use super::network::{
    build_network_status, parse_network_patch, NetworkConfigPatch, NetworkStatusDto,
};
use crate::auth::{OwnerSessions, OwnerSurfaceVerified};
use crate::config::BITLUMEN_VERSION;
use crate::db::BitlumenSettings;
use crate::error::{ApiError, LocalErrorCode};
use crate::http_torrents::{
    engine_limits_from_settings, redact_settings_json, RedactedSettingsDto,
};
use crate::mux::IsTls;
use crate::v1::{is_https_request, now_ms};
use crate::OwnerUiState;

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct OwnerConfigPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    jackett_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prowlarr_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    jackett_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prowlarr_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    auth_password: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    auth_password_overridden: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    auth_password_rev: Option<u64>,
    #[serde(rename = "DownloadRateLimit", skip_serializing_if = "Option::is_none")]
    download_rate_limit: Option<i64>,
    #[serde(rename = "UploadRateLimit", skip_serializing_if = "Option::is_none")]
    upload_rate_limit: Option<i64>,
    #[serde(rename = "ConnectionsLimit", skip_serializing_if = "Option::is_none")]
    connections_limit: Option<i64>,
    #[serde(flatten)]
    network: NetworkConfigPatch,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OwnerConfigResponse {
    ok: bool,
    has_password: bool,
    has_jackett_key: bool,
    has_prowlarr_key: bool,
    restart_required: bool,
    settings: RedactedSettingsDto,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OwnerStatusResponse {
    ok: bool,
    version: &'static str,
    port: u16,
    tls: bool,
    urls: Vec<String>,
    effective_budget_mb: u64,
    mem_used_bytes: u64,
    active_tasks: usize,
    readers: u64,
    has_password: bool,
    has_jackett_key: bool,
    has_prowlarr_key: bool,
    has_env_indexer: bool,
    network: NetworkStatusDto,
    settings: RedactedSettingsDto,
}

pub(crate) async fn handle_api_status(
    State(st): State<OwnerUiState>,
    owner_verified: Option<Extension<OwnerSurfaceVerified>>,
) -> Response {
    if !owner_verified.is_some_and(|Extension(v)| v.0) {
        return ApiError::Local(LocalErrorCode::Forbidden).into_response();
    }
    let settings = st.db.cached_settings();
    let health = st.engine.health().await.ok();
    let urls = st
        .candidate_urls
        .read()
        .map(|g| g.clone())
        .unwrap_or_default();
    let payload = build_status_payload(&st, &settings, urls, health.as_ref());
    Json(payload).into_response()
}

pub(crate) async fn handle_api_config_post(
    State(st): State<OwnerUiState>,
    parts: axum::http::request::Parts,
    Json(body): Json<Value>,
) -> Response {
    let verified = parts
        .extensions
        .get::<OwnerSurfaceVerified>()
        .is_some_and(|v| v.0);
    if !verified {
        return ApiError::Local(LocalErrorCode::Forbidden).into_response();
    }
    let patch = match parse_owner_config_patch(&body) {
        Ok(p) => p,
        Err(msg) => {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": msg })),
            )
                .into_response();
        }
    };
    let password_changed = patch.auth_password_overridden == Some(true);
    let prev_settings = st.db.cached_settings();
    let mut patch = patch;
    if password_changed {
        patch.auth_password_rev = Some(prev_settings.auth_password_rev.saturating_add(1));
    }
    let Ok(patch_val) = serde_json::to_value(patch) else {
        return ApiError::Local(LocalErrorCode::Internal).into_response();
    };
    let Ok(updated) = st
        .db
        .run_blocking(move |db| db.patch_settings(&patch_val))
        .await
    else {
        return ApiError::Local(LocalErrorCode::Internal).into_response();
    };

    st.search.clear_flavour_cache();
    let _ = st
        .engine
        .update_limits(&engine_limits_from_settings(st.cfg.is_android, &updated))
        .await;

    let effective_pw = updated.effective_password(st.cfg.auth_password.as_deref());
    let has_password = !effective_pw.is_empty();
    let restart_required = build_network_status(&st.cfg, &updated, st.local_port).restart_required;
    let mut resp = Json(OwnerConfigResponse {
        ok: true,
        has_password,
        has_jackett_key: !updated.jackett_key.trim().is_empty(),
        has_prowlarr_key: !updated.prowlarr_key.trim().is_empty(),
        restart_required,
        settings: redact_settings_json(&updated),
    })
    .into_response();
    let prev_pw = prev_settings.effective_password(st.cfg.auth_password.as_deref());
    let invalidate_sessions = password_changed
        || prev_pw != effective_pw
        || prev_settings.auth_password != updated.auth_password
        || prev_settings.auth_password_overridden != updated.auth_password_overridden
        || prev_settings.auth_password_rev != updated.auth_password_rev;
    if invalidate_sessions {
        st.owner_sessions.clear_all();
        let is_tls = parts.extensions.get::<IsTls>().is_some_and(|v| v.0);
        let secure = is_https_request(&parts.headers, is_tls);
        let hdr = if password_changed && has_password {
            let tok = st.owner_sessions.create_session(now_ms());
            OwnerSessions::set_cookie_header(&tok, secure)
        } else {
            OwnerSessions::clear_cookie_header(secure)
        };
        resp.headers_mut().insert(SET_COOKIE, hdr);
    }
    resp
}

fn build_status_payload(
    st: &OwnerUiState,
    settings: &BitlumenSettings,
    mut urls: Vec<String>,
    health: Option<&crate::ffi::EngineHealth>,
) -> OwnerStatusResponse {
    let has_env_indexer = st
        .cfg
        .indexer_url
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let effective_pw = settings.effective_password(st.cfg.auth_password.as_deref());
    let network = build_network_status(&st.cfg, settings, st.local_port);
    if network.mode == "custom"
        && network.custom_url.starts_with("https://")
        && !urls.iter().any(|u| u == &network.custom_url)
    {
        urls.insert(0, network.custom_url.clone());
    }
    let active_tasks = st.v1.requests.list_tasks().len();
    OwnerStatusResponse {
        ok: true,
        version: BITLUMEN_VERSION,
        port: st.local_port,
        tls: st.resolver.has_cert(),
        urls,
        effective_budget_mb: st.ram.effective_budget_mb(),
        mem_used_bytes: health.as_ref().map_or(0, |h| h.payload_bytes),
        active_tasks,
        readers: health.as_ref().map_or(0, |h| h.readers),
        has_password: !effective_pw.is_empty(),
        has_jackett_key: !settings.jackett_key.trim().is_empty(),
        has_prowlarr_key: !settings.prowlarr_key.trim().is_empty(),
        has_env_indexer,
        network,
        settings: redact_settings_json(settings),
    }
}

fn parse_owner_config_patch(body: &Value) -> Result<OwnerConfigPatch, String> {
    let obj = body
        .as_object()
        .ok_or_else(|| "expected JSON object".to_string())?;
    let mut patch = OwnerConfigPatch::default();

    if let Some(v) = read_opt_string(obj, "jackettUrl")? {
        patch.jackett_url = Some(validate_optional_http_url(v, "jackettUrl")?.unwrap_or_default());
    }
    if let Some(v) = read_opt_string(obj, "prowlarrUrl")? {
        patch.prowlarr_url =
            Some(validate_optional_http_url(v, "prowlarrUrl")?.unwrap_or_default());
    }
    if let Some(v) = read_opt_string(obj, "jackettKey")? {
        patch.jackett_key = Some(v.trim().to_string());
    }
    if let Some(v) = read_opt_string(obj, "prowlarrKey")? {
        patch.prowlarr_key = Some(v.trim().to_string());
    }
    if let Some(v) = read_opt_string(obj, "authPassword")? {
        patch.auth_password = Some(if v.trim().is_empty() {
            String::new()
        } else {
            v.to_string()
        });
        patch.auth_password_overridden = Some(true);
    }
    for (flag_name, target) in [
        ("clearJackettKey", &mut patch.jackett_key),
        ("clearProwlarrKey", &mut patch.prowlarr_key),
    ] {
        if let Some(clear_val) = obj.get(flag_name) {
            let flag = clear_val
                .as_bool()
                .ok_or_else(|| format!("{flag_name} must be a boolean"))?;
            if flag {
                *target = Some(String::new());
            }
        }
    }
    for clear_field in ["clearAuthPassword", "clearPassword"] {
        if let Some(clear_val) = obj.get(clear_field) {
            let flag = clear_val
                .as_bool()
                .ok_or_else(|| format!("{clear_field} must be a boolean"))?;
            if flag {
                patch.auth_password = Some(String::new());
                patch.auth_password_overridden = Some(true);
            }
        }
    }

    patch.download_rate_limit = validate_int_range_alias(
        obj,
        ("downloadRateLimit", "DownloadRateLimit"),
        0,
        10_000_000,
    )?;
    patch.upload_rate_limit =
        validate_int_range_alias(obj, ("uploadRateLimit", "UploadRateLimit"), 0, 10_000_000)?;
    patch.connections_limit =
        validate_int_range_alias(obj, ("connectionsLimit", "ConnectionsLimit"), 1, 10_000)?;
    patch.network = parse_network_patch(obj)?;
    Ok(patch)
}

fn validate_optional_http_url(raw: &str, field: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed = Url::parse(trimmed).map_err(|_| format!("invalid {field}"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(format!("{field} must use http or https"));
    }
    Ok(Some(trimmed.to_string()))
}

fn validate_int_range_alias(
    obj: &Map<String, Value>,
    names: (&str, &str),
    min_val: i64,
    max_val: i64,
) -> Result<Option<i64>, String> {
    let (primary, alias) = names;
    let Some(val) = obj.get(primary).or_else(|| obj.get(alias)) else {
        return Ok(None);
    };
    let n = val
        .as_i64()
        .ok_or_else(|| format!("{primary} must be an integer"))?;
    if n < min_val || n > max_val {
        return Err(format!("{primary} must be between {min_val} and {max_val}"));
    }
    Ok(Some(n))
}

fn read_opt_string<'a>(
    obj: &'a Map<String, Value>,
    field: &str,
) -> Result<Option<&'a str>, String> {
    match obj.get(field) {
        None => Ok(None),
        Some(v) => v
            .as_str()
            .map(Some)
            .ok_or_else(|| format!("{field} must be a string")),
    }
}

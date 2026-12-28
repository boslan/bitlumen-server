use axum::extract::{Extension, State};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;
use serde_json::{json, Value};

use crate::error::{ApiError, LocalErrorCode};
use crate::SearchRouteState;

use super::{public_source_views, sources, PublicSourceView};

#[derive(Serialize)]
struct SourcesResponseDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    ok: Option<bool>,
    sources: Vec<PublicSourceView>,
    #[serde(rename = "disabledSourceIds")]
    disabled_source_ids: Vec<String>,
}

pub(crate) async fn handle_api_sources_get(
    State(st): State<SearchRouteState>,
    owner_verified: Option<Extension<crate::auth::OwnerSurfaceVerified>>,
) -> Response {
    if !owner_verified.is_some_and(|Extension(v)| v.0) {
        return ApiError::Local(LocalErrorCode::Forbidden).into_response();
    }
    let settings = st.db.cached_settings();
    Json(SourcesResponseDto {
        ok: None,
        sources: public_source_views(&st.cfg, &settings),
        disabled_source_ids: settings.disabled_source_ids.clone(),
    })
    .into_response()
}

pub(crate) async fn handle_api_sources_post(
    State(st): State<SearchRouteState>,
    owner_verified: Option<Extension<crate::auth::OwnerSurfaceVerified>>,
    Json(body): Json<Value>,
) -> Response {
    if !owner_verified.is_some_and(|Extension(v)| v.0) {
        return ApiError::Local(LocalErrorCode::Forbidden).into_response();
    }
    let Some(obj) = body.as_object() else {
        return ApiError::Local(LocalErrorCode::InvalidRequest).into_response();
    };
    match sources::apply_sources_patch(&st, obj).await {
        Ok((sources, disabled_source_ids)) => Json(SourcesResponseDto {
            ok: Some(true),
            sources,
            disabled_source_ids,
        })
        .into_response(),
        Err((status, msg)) => (status, Json(json!({ "error": msg }))).into_response(),
    }
}

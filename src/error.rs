#![forbid(unsafe_code)]

use axum::http::header::{CACHE_CONTROL, RETRY_AFTER};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use source_protocol::wire::ErrorBody;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalErrorCode {
    Forbidden,
    InvalidPassword,
    CodeNotFound,
    DeviceNotFound,
    GroupNotFound,
    TaskNotFound,
    BadField(&'static str),
    InvalidRequest,
    Internal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApiError {
    BadRequest {
        code: &'static str,
        field: Option<&'static str>,
    },
    AuthorizationPending {
        interval: u64,
    },
    Unauthorized(&'static str),
    Forbidden(&'static str),
    NotFound(&'static str),
    Gone(&'static str),
    #[allow(dead_code)]
    UnsupportedMediaType(&'static str),
    TooManyRequests {
        code: &'static str,
        retry_after_sec: Option<u64>,
    },
    ServiceUnavailable {
        code: &'static str,
        retry_after_sec: u64,
    },
    Internal(&'static str),
    Local(LocalErrorCode),
}

impl ApiError {
    pub(crate) fn bad_request(code: &'static str) -> Self {
        Self::BadRequest { code, field: None }
    }

    pub(crate) fn bad_field(field: &'static str) -> Self {
        Self::BadRequest {
            code: "bad_request",
            field: Some(field),
        }
    }

    fn into_parts(self) -> (StatusCode, ErrorBody, Option<u64>) {
        match self {
            Self::BadRequest { code, field } => {
                let body = match field {
                    Some(f) => ErrorBody::bad_field(f),
                    None => ErrorBody::code(code),
                };
                (StatusCode::BAD_REQUEST, body, None)
            }
            Self::AuthorizationPending { interval } => (
                StatusCode::BAD_REQUEST,
                ErrorBody {
                    error: "authorization_pending".to_string(),
                    interval: Some(interval),
                    ..ErrorBody::default()
                },
                None,
            ),
            Self::Unauthorized(code) => (StatusCode::UNAUTHORIZED, ErrorBody::code(code), None),
            Self::Forbidden(code) => (StatusCode::FORBIDDEN, ErrorBody::code(code), None),
            Self::NotFound(code) => (StatusCode::NOT_FOUND, ErrorBody::code(code), None),
            Self::Gone(code) => (StatusCode::GONE, ErrorBody::code(code), None),
            Self::UnsupportedMediaType(code) => (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                ErrorBody::code(code),
                None,
            ),
            Self::TooManyRequests {
                code,
                retry_after_sec,
            } => (
                StatusCode::TOO_MANY_REQUESTS,
                ErrorBody::code(code),
                retry_after_sec,
            ),
            Self::ServiceUnavailable {
                code,
                retry_after_sec,
            } => (
                StatusCode::SERVICE_UNAVAILABLE,
                ErrorBody::code(code),
                Some(retry_after_sec),
            ),
            Self::Internal(code) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                ErrorBody::code(code),
                None,
            ),
            Self::Local(local) => local_error_parts(local),
        }
    }
}

fn local_error_parts(code: LocalErrorCode) -> (StatusCode, ErrorBody, Option<u64>) {
    match code {
        LocalErrorCode::Forbidden => (StatusCode::FORBIDDEN, ErrorBody::code("forbidden"), None),
        LocalErrorCode::InvalidPassword => (
            StatusCode::UNAUTHORIZED,
            ErrorBody::code("invalid_password"),
            None,
        ),
        LocalErrorCode::CodeNotFound => (
            StatusCode::NOT_FOUND,
            ErrorBody::code("code_not_found"),
            None,
        ),
        LocalErrorCode::DeviceNotFound => (
            StatusCode::NOT_FOUND,
            ErrorBody::code("device_not_found"),
            None,
        ),
        LocalErrorCode::GroupNotFound => (
            StatusCode::NOT_FOUND,
            ErrorBody::code("group_not_found"),
            None,
        ),
        LocalErrorCode::TaskNotFound => (
            StatusCode::NOT_FOUND,
            ErrorBody::code("task_not_found"),
            None,
        ),
        LocalErrorCode::BadField(field) => {
            (StatusCode::BAD_REQUEST, ErrorBody::bad_field(field), None)
        }
        LocalErrorCode::InvalidRequest => (
            StatusCode::BAD_REQUEST,
            ErrorBody::code("bad_request"),
            None,
        ),
        LocalErrorCode::Internal => (
            StatusCode::INTERNAL_SERVER_ERROR,
            ErrorBody::code("internal_error"),
            None,
        ),
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, body, retry_after_sec) = self.into_parts();
        let mut resp = (status, Json(body)).into_response();
        if matches!(
            status,
            StatusCode::GONE | StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
        ) {
            resp.headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        }
        if let Some(secs) = retry_after_sec {
            resp.headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from(secs.max(1)));
        }
        resp
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::mem::size_of;

    #[test]
    fn api_error_is_compact() {
        assert!(
            size_of::<ApiError>() <= 64,
            "ApiError size {} exceeds 64 bytes",
            size_of::<ApiError>()
        );
    }

    #[test]
    fn api_error_sets_no_store_and_retry_after_headers() {
        let gone = ApiError::Gone("link_expired").into_response();
        assert_eq!(gone.status(), StatusCode::GONE);
        assert_eq!(gone.headers().get(CACHE_CONTROL).unwrap(), "no-store");

        let busy = ApiError::ServiceUnavailable {
            code: "busy",
            retry_after_sec: 0,
        }
        .into_response();
        assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(busy.headers().get(CACHE_CONTROL).unwrap(), "no-store");
        assert_eq!(busy.headers().get(RETRY_AFTER).unwrap(), "1");

        let limited = ApiError::TooManyRequests {
            code: "too_many_requests",
            retry_after_sec: Some(15),
        }
        .into_response();
        assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(limited.headers().get(CACHE_CONTROL).unwrap(), "no-store");
        assert_eq!(limited.headers().get(RETRY_AFTER).unwrap(), "15");
    }

    #[tokio::test]
    async fn api_error_formats_pending_and_local_bodies() {
        let pending = ApiError::AuthorizationPending { interval: 3 }.into_response();
        assert_eq!(pending.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(pending.into_body(), 1024)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "error": "authorization_pending", "interval": 3 })
        );

        let local = ApiError::Local(LocalErrorCode::BadField("code")).into_response();
        assert_eq!(local.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(local.into_body(), 1024).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["error"], "bad_request");
        assert_eq!(json["field"], "code");

        assert_eq!(
            ApiError::Local(LocalErrorCode::DeviceNotFound)
                .into_response()
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            ApiError::Local(LocalErrorCode::InvalidPassword)
                .into_response()
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }
}

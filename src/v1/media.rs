#![forbid(unsafe_code)]

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::header::{ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use platform_media::subtitles::{convert_to_vtt, SidecarKind, SIDECAR_MAX_BYTES};
use source_protocol::sign::{sign_url, verify_url_status, SignedUrl, UrlAuth};
use source_protocol::wire::SubtitleItem;

use crate::auth::normalize_info_hash;
use crate::error::ApiError;
use crate::ffi::{CancelFlag, StreamOpenOpts};
use crate::http_stream::{content_type_for_path, serve_torrent_file_range};
use crate::types::{FileIndex, TorrentFileStat};

use super::match_kept::SignedUrlCtx;
use super::resolve_hls::pick_v1_file_index;
use super::{now_ms, V1RouteState};

pub(super) fn signed_stream_url(ctx: &SignedUrlCtx<'_>, hash: &str, file_spec: &str) -> String {
    let sign_id = format!("v1stream:{hash}:{file_spec}");
    let sig = sign_url(ctx.secret, &sign_id, ctx.exp);
    format!(
        "{}/api/v1/stream/{hash}/{file_spec}?exp={}&sig={sig}",
        ctx.base, ctx.exp
    )
}

pub(super) fn signed_subtitle_url(
    ctx: &SignedUrlCtx<'_>,
    hash: &str,
    file_spec: &str,
    track_idx: i64,
) -> String {
    let sign_id = format!("v1sub:{hash}:{file_spec}:{track_idx}");
    let sig = sign_url(ctx.secret, &sign_id, ctx.exp);
    format!(
        "{}/api/v1/subtitle/{hash}/{file_spec}/{track_idx}.vtt?exp={}&sig={sig}",
        ctx.base, ctx.exp
    )
}

pub(super) fn verify_signed_query(secret: &[u8], scope: &str, uri: &Uri) -> Result<i64, ApiError> {
    let mut exp: Option<i64> = None;
    let mut sig = String::new();
    for (k, v) in url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()) {
        if k == "exp" {
            exp = v.parse::<i64>().ok();
        } else if k == "sig" {
            sig = v.into_owned();
        }
    }
    let Some(exp) = exp else {
        return Err(ApiError::Forbidden("bad_signature"));
    };
    match verify_url_status(
        secret,
        SignedUrl {
            id: scope,
            exp,
            sig: &sig,
        },
        now_ms(),
    ) {
        UrlAuth::Valid => Ok(exp),
        UrlAuth::Expired => Err(ApiError::Gone("link_expired")),
        UrlAuth::Invalid => Err(ApiError::Forbidden("bad_signature")),
    }
}

async fn load_cached_file_stats(st: &V1RouteState, hash: &str) -> Vec<TorrentFileStat> {
    let h = hash.to_string();
    if let Ok(Some(json)) = st
        .db
        .run_blocking(move |db| db.load_info_cache_stats(&h))
        .await
    {
        if let Ok(list) = serde_json::from_str::<Vec<TorrentFileStat>>(&json) {
            if !list.is_empty() {
                return list;
            }
        }
    }
    st.engine
        .get(hash, 0, None)
        .await
        .map(|s| s.file_stats)
        .unwrap_or_default()
}

pub(crate) async fn handle_v1_stream(
    State(st): State<V1RouteState>,
    Path((hash_raw, file_spec)): Path<(String, String)>,
    parts: axum::http::request::Parts,
) -> Response {
    let method = parts.method;
    let headers = parts.headers;
    let uri = parts.uri;
    if method != axum::http::Method::GET && method != axum::http::Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let Some(hash) = normalize_info_hash(&hash_raw) else {
        return ApiError::NotFound("not_found").into_response();
    };
    let scope = format!("v1stream:{hash}:{file_spec}");
    if let Err(err) = verify_signed_query(&st.v1.stream_secret, &scope, &uri) {
        return err.into_response();
    }

    let files = load_cached_file_stats(&st, &hash).await;
    let file_index = if let Ok(raw) = file_spec.parse::<i64>() {
        let Some(idx) = FileIndex::from_i64(raw) else {
            return ApiError::NotFound("not_found").into_response();
        };
        idx
    } else {
        match pick_v1_file_index(&files, &file_spec) {
            Ok(idx) => idx,
            Err(err) if err.status == StatusCode::SERVICE_UNAVAILABLE => {
                return ApiError::ServiceUnavailable {
                    code: "not_ready",
                    retry_after_sec: 2,
                }
                .into_response();
            }
            Err(_) => return ApiError::NotFound("not_found").into_response(),
        }
    };

    if method == axum::http::Method::HEAD {
        let Some(entry) = files.iter().find(|f| f.id == file_index.as_i64()) else {
            return ApiError::NotFound("not_found").into_response();
        };
        let len = u64::try_from(entry.length.max(0)).unwrap_or(0);
        return Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, content_type_for_path(&entry.path))
            .header(ACCEPT_RANGES, "bytes")
            .header(CONTENT_LENGTH, len.to_string())
            .header("x-content-type-options", "nosniff")
            .header("content-security-policy", "sandbox")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    st.ram.notify_stream_opened();
    st.v1.requests.note_task_activity(&hash);
    if st.engine.get(&hash, 0, None).await.is_err() {
        return ApiError::NotFound("not_found").into_response();
    }
    match serve_torrent_file_range(
        &st.engine,
        &st.torrents,
        &method,
        (&headers, &hash, file_index),
    )
    .await
    {
        Ok(resp) => resp,
        Err(err) if err.status == StatusCode::NOT_FOUND => {
            ApiError::NotFound("not_found").into_response()
        }
        Err(_) => ApiError::ServiceUnavailable {
            code: "not_ready",
            retry_after_sec: 2,
        }
        .into_response(),
    }
}

pub(crate) async fn handle_v1_subtitle(
    State(st): State<V1RouteState>,
    uri: Uri,
    Path((hash_raw, file_spec, track_raw)): Path<(String, String, String)>,
) -> Response {
    let Some(hash) = normalize_info_hash(&hash_raw) else {
        return ApiError::NotFound("not_found").into_response();
    };
    let Some(idx_str) = track_raw.strip_suffix(".vtt") else {
        return ApiError::NotFound("not_found").into_response();
    };
    let Ok(raw_idx) = idx_str.parse::<i64>() else {
        return ApiError::NotFound("not_found").into_response();
    };
    let Some(file_index) = FileIndex::from_i64(raw_idx) else {
        return ApiError::NotFound("not_found").into_response();
    };
    let scope = format!("v1sub:{hash}:{file_spec}:{file_index}");
    if let Err(err) = verify_signed_query(&st.v1.stream_secret, &scope, &uri) {
        return err.into_response();
    }
    let files = load_cached_file_stats(&st, &hash).await;
    let Some(entry) = files.iter().find(|f| f.id == file_index.as_i64()) else {
        return ApiError::NotFound("not_found").into_response();
    };
    let Some(kind) = SidecarKind::from_ext(&entry.path) else {
        return ApiError::NotFound("not_found").into_response();
    };
    if entry.length <= 0 || entry.length > SIDECAR_MAX_BYTES as i64 {
        return ApiError::NotFound("not_found").into_response();
    }
    let total = entry.length as usize;
    let Ok(stream) = st
        .engine
        .open_stream(StreamOpenOpts {
            link_or_hash: &hash,
            file_index: file_index.as_i64(),
            first_offset: 0,
            is_range: false,
            wait_ms: 15_000,
            cancel: Some(CancelFlag::new()),
        })
        .await
    else {
        return ApiError::ServiceUnavailable {
            code: "not_ready",
            retry_after_sec: 2,
        }
        .into_response();
    };
    let cancel = CancelFlag::new();
    let mut buf = Vec::with_capacity(total);
    while buf.len() < total {
        let want = (total - buf.len()).min(256 * 1024);
        match stream.read_at(buf.len() as i64, want, cancel.clone()).await {
            Ok(chunk) if !chunk.is_empty() => buf.extend_from_slice(&chunk),
            _ => break,
        }
    }
    if buf.is_empty() {
        return ApiError::NotFound("not_found").into_response();
    }
    let Ok(vtt) =
        convert_to_vtt(st.decoder.ffmpeg_bin(), st.decoder.ffmpeg_dir(), &buf, kind).await
    else {
        return ApiError::Internal("internal_error").into_response();
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/vtt; charset=utf-8")
        .header(CONTENT_LENGTH, vtt.len().to_string())
        .body(Body::from(vtt))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn infer_sidecar_lang(path: &str) -> String {
    let file = path.rsplit('/').next().unwrap_or(path);
    let parts: Vec<&str> = file.split('.').collect();
    if parts.len() >= 3 {
        let candidate = parts[parts.len() - 2].to_ascii_lowercase();
        if matches!(candidate.len(), 2 | 3) && candidate.bytes().all(|b| b.is_ascii_alphabetic()) {
            return candidate;
        }
    }
    "und".to_string()
}

pub(super) fn find_sidecar_subtitles(
    files: &[TorrentFileStat],
    video: &TorrentFileStat,
    sign_ctx: &SignedUrlCtx<'_>,
    target: (&str, &str),
) -> Vec<SubtitleItem> {
    let (hash, file_spec) = target;
    let video_dir = video.path.rsplit_once('/').map_or("", |(d, _)| d);
    let video_stem = video
        .path
        .rsplit('/')
        .next()
        .unwrap_or(&video.path)
        .rsplit_once('.')
        .map_or(video.path.as_str(), |(s, _)| s)
        .to_ascii_lowercase();
    let mut out = Vec::new();
    for f in files {
        if out.len() >= 16
            || f.id == video.id
            || f.length <= 0
            || f.length > SIDECAR_MAX_BYTES as i64
        {
            continue;
        }
        if SidecarKind::from_ext(&f.path).is_none() {
            continue;
        }
        let sub_dir = f.path.rsplit_once('/').map_or("", |(d, _)| d);
        let sub_name = f
            .path
            .rsplit('/')
            .next()
            .unwrap_or(&f.path)
            .to_ascii_lowercase();
        let in_same_dir = sub_dir == video_dir || sub_dir.to_ascii_lowercase().ends_with("/subs");
        if !in_same_dir && !sub_name.starts_with(&video_stem) {
            continue;
        }
        let lang = infer_sidecar_lang(&f.path);
        out.push(SubtitleItem {
            id: f.id.to_string(),
            url: signed_subtitle_url(sign_ctx, hash, file_spec, f.id),
            lang: lang.clone(),
            label: f.path.rsplit('/').next().unwrap_or(&lang).to_string(),
            format: "vtt".to_string(),
        });
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn sidecar_discovery_ignores_oversized_and_non_subtitle_files() {
        let video = TorrentFileStat {
            id: 1,
            path: "Movie/Film.2024.mkv".to_string(),
            length: 1_000_000,
        };
        let files = vec![
            video.clone(),
            TorrentFileStat {
                id: 2,
                path: "Movie/Film.2024.ru.srt".to_string(),
                length: 40_000,
            },
            TorrentFileStat {
                id: 3,
                path: "Movie/Subs/eng.ass".to_string(),
                length: 25_000,
            },
            TorrentFileStat {
                id: 4,
                path: "Movie/huge.srt".to_string(),
                length: (SIDECAR_MAX_BYTES as i64) + 1,
            },
            TorrentFileStat {
                id: 5,
                path: "Movie/poster.jpg".to_string(),
                length: 50_000,
            },
        ];
        let ctx = SignedUrlCtx {
            base: "http://127.0.0.1:8090",
            secret: b"0123456789abcdef0123456789abcdef",
            exp: 9_999_999_999,
        };
        let subs = find_sidecar_subtitles(&files, &video, &ctx, ("abcdef", "1"));
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0].lang, "ru");
        assert!(subs[0].url.contains("/api/v1/subtitle/abcdef/1/2.vtt?"));
        assert_eq!(subs[1].lang, "und");
    }
}

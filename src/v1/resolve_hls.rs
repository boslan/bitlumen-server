#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};

use crate::auth::normalize_info_hash;
use crate::decoder::hls::demuxed::{DemuxedMasterReq, DemuxedReq, TrackKind};
use crate::decoder::hls::{HlsResourceReq, PROBE_WAIT_CAP};
use crate::error::ApiError;
use crate::http_torrents::{HttpError, TorrentMeta};
use crate::types::{AudioOrdinal, FileIndex, TorrentFileStat};

use super::episode_pick::{parse_episode_spec, pick_torrent_file};
use super::media::verify_signed_query;
use super::V1RouteState;

const MASTER_TOTAL_BUDGET: Duration = Duration::from_secs(12);
const MASTER_METADATA_WAIT_MS: i64 = 10_000;
const SEGMENT_METADATA_WAIT_MS: i64 = 15_000;
const MIN_MASTER_PROBE_WAIT: Duration = Duration::from_secs(2);

fn master_probe_budget(elapsed: Duration) -> Duration {
    MASTER_TOTAL_BUDGET
        .saturating_sub(elapsed)
        .clamp(MIN_MASTER_PROBE_WAIT, PROBE_WAIT_CAP)
}

async fn resolve_v1_target(
    st: &V1RouteState,
    hash: &str,
    file_spec: &str,
    resource: &str,
) -> Result<(FileIndex, Option<Duration>), HttpError> {
    let is_master = resource == "master.m3u8";
    let started_at = Instant::now();
    let wait_ms = if is_master {
        MASTER_METADATA_WAIT_MS
    } else {
        SEGMENT_METADATA_WAIT_MS
    };
    let file_index = resolve_v1_file_index(st, hash, file_spec, wait_ms).await?;
    let probe_wait = is_master.then(|| master_probe_budget(started_at.elapsed()));
    Ok((file_index, probe_wait))
}

async fn resolve_v1_file_index(
    st: &V1RouteState,
    hash: &str,
    file_spec: &str,
    wait_ms: i64,
) -> Result<FileIndex, HttpError> {
    if let Ok(raw) = file_spec.parse::<i64>() {
        if let Some(idx) = FileIndex::from_i64(raw) {
            return Ok(idx);
        }
    }
    let status = match st.torrents.activate_and_get(hash, Some(wait_ms)).await {
        Ok(s) => s,
        Err(err) => {
            let Some(link) = st.v1.get_magnet(hash) else {
                return Err(err);
            };
            let added = st
                .torrents
                .add(&link, TorrentMeta::default(), false)
                .await?;
            if added.file_stats.is_empty() && wait_ms > 0 {
                st.torrents.activate_and_get(hash, Some(wait_ms)).await?
            } else {
                added
            }
        }
    };
    pick_v1_file_index(&status.file_stats, file_spec)
}

pub(super) fn pick_v1_file_index(
    files: &[TorrentFileStat],
    file_spec: &str,
) -> Result<FileIndex, HttpError> {
    if files.is_empty() {
        return Err(HttpError::warming_up("Torrent metadata still warming up"));
    }
    let query = parse_episode_spec(file_spec);
    let picked = pick_torrent_file(files, &query);
    if query.season.is_some() && query.episode.is_some() {
        return picked
            .and_then(|f| FileIndex::from_i64(f.id))
            .ok_or_else(|| HttpError::not_found("Episode not found in torrent"));
    }
    Ok(picked
        .and_then(|f| FileIndex::from_i64(f.id))
        .unwrap_or(FileIndex::FIRST))
}

fn validate_sid(raw: &str) -> Result<String, ApiError> {
    if (1..=32).contains(&raw.len())
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Ok(raw.to_string())
    } else {
        Err(ApiError::bad_field("sid"))
    }
}

struct HlsQuery {
    audio_ordinal: AudioOrdinal,
    start_sec: i64,
    sid: Option<String>,
    version: Option<u64>,
}

fn parse_hls_query(uri: &Uri) -> Result<HlsQuery, ApiError> {
    let mut map: HashMap<String, String> = HashMap::new();
    for (k, v) in url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()) {
        map.insert(k.into_owned(), v.into_owned());
    }
    let audio_ordinal = map
        .get("audio")
        .and_then(|v| v.parse::<i64>().ok())
        .and_then(AudioOrdinal::from_i64)
        .unwrap_or(AudioOrdinal::FIRST);
    let start_sec = map
        .get("start")
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|&n| n >= 0)
        .unwrap_or(0);
    let version = map.get("v").and_then(|v| v.parse::<u64>().ok());
    let sid = match map.get("sid") {
        Some(raw) => Some(validate_sid(raw)?),
        None => None,
    };
    Ok(HlsQuery {
        audio_ordinal,
        start_sec,
        sid,
        version,
    })
}

fn query_sig(uri: &Uri) -> String {
    url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
        .find(|(k, _)| k == "sig")
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default()
}

pub(crate) async fn handle_v1_hls(
    State(st): State<V1RouteState>,
    method: Method,
    uri: Uri,
    Path((hash_raw, file_spec, resource)): Path<(String, String, String)>,
) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let Some(hash) = normalize_info_hash(&hash_raw) else {
        return ApiError::NotFound("not_found").into_response();
    };
    let sign_id = format!("v1hls:{hash}:{file_spec}");
    let exp = match verify_signed_query(&st.v1.stream_secret, &sign_id, &uri) {
        Ok(e) => e,
        Err(err) => return err.into_response(),
    };
    let q = match parse_hls_query(&uri) {
        Ok(q) => q,
        Err(err) => return err.into_response(),
    };
    let sig = query_sig(&uri);
    if method == Method::GET {
        st.ram.notify_stream_opened();
        st.v1.requests.note_task_activity(&hash);
    }
    let (file_index, probe_wait) = match resolve_v1_target(&st, &hash, &file_spec, &resource).await
    {
        Ok(pair) => pair,
        Err(err) => return err.into_response(),
    };
    let extra_query = format!(
        "exp={exp}&sig={}",
        percent_encoding::utf8_percent_encode(&sig, percent_encoding::NON_ALPHANUMERIC)
    );
    let res = if resource == "master.m3u8" {
        st.decoder
            .hls
            .serve_demuxed_master(DemuxedMasterReq {
                method: &method,
                hash: &hash,
                file_index,
                sid: q.sid.as_deref(),
                probe_wait,
                extra_query: &extra_query,
            })
            .await
    } else {
        st.decoder
            .hls
            .handle_resource_with_suffix(
                HlsResourceReq {
                    method: &method,
                    hash: &hash,
                    resource: &resource,
                    file_index,
                    audio_ordinal: q.audio_ordinal,
                    start_sec: q.start_sec,
                    sid: q.sid.as_deref(),
                    probe_wait,
                },
                Some(&extra_query),
            )
            .await
    };
    match res {
        Ok(resp) => resp,
        Err(err) => err.into_response(),
    }
}

pub(crate) async fn handle_v1_hls_track(
    State(st): State<V1RouteState>,
    method: Method,
    uri: Uri,
    Path((hash_raw, file_spec, track_raw, resource)): Path<(String, String, String, String)>,
) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let Some(hash) = normalize_info_hash(&hash_raw) else {
        return ApiError::NotFound("not_found").into_response();
    };
    let Some(track) = TrackKind::parse(&track_raw) else {
        return ApiError::NotFound("not_found").into_response();
    };
    let sign_id = format!("v1hls:{hash}:{file_spec}");
    let exp = match verify_signed_query(&st.v1.stream_secret, &sign_id, &uri) {
        Ok(e) => e,
        Err(err) => return err.into_response(),
    };
    let q = match parse_hls_query(&uri) {
        Ok(q) => q,
        Err(err) => return err.into_response(),
    };
    let sig = query_sig(&uri);
    if method == Method::GET {
        st.ram.notify_stream_opened();
        st.v1.requests.note_task_activity(&hash);
    }
    let file_index =
        match resolve_v1_file_index(&st, &hash, &file_spec, SEGMENT_METADATA_WAIT_MS).await {
            Ok(idx) => idx,
            Err(err) => return err.into_response(),
        };
    let extra_query = format!(
        "exp={exp}&sig={}",
        percent_encoding::utf8_percent_encode(&sig, percent_encoding::NON_ALPHANUMERIC)
    );
    match st
        .decoder
        .hls
        .handle_demuxed_resource(DemuxedReq {
            method: &method,
            hash: &hash,
            file_index,
            track,
            resource: &resource,
            sid: q.sid.as_deref(),
            version: q.version,
            extra_query: &extra_query,
        })
        .await
    {
        Ok(resp) => resp,
        Err(err) => err.into_response(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn pick_v1_file_index_answers_503_while_metadata_empty_and_404_when_episode_absent() {
        let warming = pick_v1_file_index(&[], "s4e3").unwrap_err();
        assert_eq!(warming.status, StatusCode::SERVICE_UNAVAILABLE);
        let warming_resp = warming.into_response();
        assert_eq!(
            warming_resp
                .headers()
                .get(axum::http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("2")
        );
        let auto_warming = pick_v1_file_index(&[], "auto").unwrap_err();
        assert_eq!(auto_warming.status, StatusCode::SERVICE_UNAVAILABLE);

        let files = vec![
            TorrentFileStat {
                id: 41,
                path: "04 сезон, 01 эп. (Kinozal-Reliz).mp4".into(),
                length: 3_766,
            },
            TorrentFileStat {
                id: 43,
                path: "04 сезон, 03 эп. (Kinozal-Reliz).mp4".into(),
                length: 4_043,
            },
        ];
        assert_eq!(pick_v1_file_index(&files, "s4e3").unwrap().as_i64(), 43);
        let missing = pick_v1_file_index(&files, "s4e99").unwrap_err();
        assert_eq!(missing.status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn master_probe_budget_stays_within_client_manifest_timeout() {
        assert_eq!(master_probe_budget(Duration::ZERO), PROBE_WAIT_CAP);
        assert_eq!(
            master_probe_budget(Duration::from_secs(9)),
            Duration::from_secs(3)
        );
        assert_eq!(
            master_probe_budget(Duration::from_secs(11)),
            MIN_MASTER_PROBE_WAIT
        );
    }

    #[test]
    fn validate_sid_accepts_safe_tokens_and_rejects_injection() {
        assert_eq!(validate_sid("tv_1-abc").unwrap(), "tv_1-abc");
        assert!(validate_sid("").is_err());
        assert!(validate_sid("a&b").is_err());
        assert!(validate_sid(&"x".repeat(33)).is_err());
    }
}

#![forbid(unsafe_code)]

use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::http::header::{ETAG, IF_NONE_MATCH};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use source_protocol::wire::{JobStatsWire, JobWire, ProgressResponse};

use crate::decoder::hls::PROBE_WAIT_CAP;
use crate::error::ApiError;
use crate::http_torrents::TorrentMeta;
use crate::mux::PeerAddr;

use super::request_store::ActiveJob;
use super::resolve_hls::pick_v1_file_index;
use super::{require_v1_device, V1RouteState};

const PROGRESS_HOLD_MAX: Duration = Duration::from_secs(25);
const PROGRESS_STATS_TICK: Duration = Duration::from_secs(2);
const METADATA_WAIT_MS: i64 = 15_000;

#[derive(Deserialize, Default)]
pub(crate) struct RequestBody {
    source_id: Option<String>,
}

fn spawn_warmup_job(st: V1RouteState, job: ActiveJob, link: String) {
    tokio::spawn(async move {
        st.v1
            .requests
            .set_job_phase(&job.id, "fetching", Some("fetching".to_string()));
        let added = match st.torrents.add(&link, TorrentMeta::default(), false).await {
            Ok(s) => s,
            Err(err) => {
                st.v1
                    .requests
                    .set_job_phase(&job.id, "failed", Some(err.message));
                return;
            }
        };
        let status = if added.file_stats.is_empty() {
            match st
                .torrents
                .activate_and_get(&job.hash, Some(METADATA_WAIT_MS))
                .await
            {
                Ok(s) => s,
                Err(err) => {
                    st.v1
                        .requests
                        .set_job_phase(&job.id, "failed", Some(err.message));
                    return;
                }
            }
        } else {
            added
        };
        if let Ok(stats_json) = serde_json::to_string(&status.file_stats) {
            let hash_c = job.hash.clone();
            if let Ok(blob) = st.engine.export_torrent(&hash_c).await {
                if !blob.is_empty() {
                    let _ = st
                        .db
                        .run_blocking(move |db| {
                            db.save_info_cache_with_stats(&hash_c, &blob, Some(&stats_json))
                        })
                        .await;
                }
            }
        }
        let Ok(file_index) = pick_v1_file_index(&status.file_stats, &job.file_spec) else {
            st.v1
                .requests
                .set_job_phase(&job.id, "failed", Some("not_found".to_string()));
            return;
        };
        st.v1
            .requests
            .set_job_phase(&job.id, "packaging", Some("probing".to_string()));
        let _ = st
            .decoder
            .prober
            .probe_within(&job.hash, file_index, PROBE_WAIT_CAP)
            .await;
        st.v1.requests.set_job_phase(&job.id, "done", None);
    });
}

pub(crate) async fn handle_v1_request(
    State(st): State<V1RouteState>,
    headers: HeaderMap,
    peer: Option<axum::extract::Extension<PeerAddr>>,
    body: Option<Json<RequestBody>>,
) -> Response {
    if let Err(resp) = require_v1_device(&st, &headers, peer.map(|e| e.0)).await {
        return *resp;
    }
    let source_id = body
        .and_then(|b| b.0.source_id)
        .unwrap_or_default()
        .trim()
        .to_string();
    if source_id.is_empty() {
        return ApiError::bad_field("source_id").into_response();
    }
    let sid_lookup = source_id.clone();
    let cached = st
        .db
        .run_blocking(move |db| db.get_resolved_link(&sid_lookup))
        .await
        .ok()
        .flatten();
    let (hash, file_spec, link) = match cached {
        Some(row) => (row.hash, row.file_spec, row.link),
        None => {
            let Some((h, spec)) = source_id.split_once(':') else {
                return ApiError::NotFound("not_found").into_response();
            };
            let Some(link) = st.v1.get_magnet(h) else {
                return ApiError::NotFound("not_found").into_response();
            };
            (h.to_ascii_lowercase(), spec.to_string(), link)
        }
    };
    let job = st.v1.requests.register_job(&source_id, &hash, &file_spec);
    if job.phase == "queued" {
        spawn_warmup_job(st.clone(), job.clone(), link);
    }
    let wire = JobWire {
        id: Some(job.id),
        phase: Some(job.phase.to_string()),
        step: job.step,
        ..JobWire::default()
    };
    (StatusCode::ACCEPTED, Json(wire)).into_response()
}

pub(crate) async fn handle_v1_request_delete(
    State(st): State<V1RouteState>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> Response {
    if let Err(resp) = require_v1_device(&st, &headers, None).await {
        return *resp;
    }
    let Some((hash, can_evict)) = st.v1.requests.remove_job(job_id.trim()) else {
        return ApiError::NotFound("not_found").into_response();
    };
    if can_evict {
        let active_readers = st
            .engine
            .get(&hash, 0, None)
            .await
            .map_or(0, |s| s.active_readers);
        if active_readers == 0 {
            let _ = st
                .v1
                .requests
                .evict_task(&st.engine, &st.decoder, &hash)
                .await;
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

fn strip_etag(raw: &str) -> &str {
    let trimmed = raw.trim();
    let no_weak = trimmed.strip_prefix("W/").unwrap_or(trimmed);
    no_weak.trim_matches('"')
}

async fn snapshot_progress(st: &V1RouteState, source_id: &str) -> (bool, Option<JobWire>, String) {
    let Some(job) = st.v1.requests.job_for_source(source_id) else {
        return (false, None, "none".to_string());
    };
    let playable = job.phase == "done";
    let eng_stat = st.engine.get(&job.hash, 0, None).await.ok();
    let stats = eng_stat.as_ref().map(|s| JobStatsWire {
        download_bps: Some(s.download_speed.max(0.0).round()),
        peers: Some(u64::try_from(s.total_peers.max(0)).unwrap_or(0)),
        seeders: Some(u64::try_from(s.connected_seeders.max(0)).unwrap_or(0)),
        total_bytes: Some(u64::try_from(s.torrent_size.max(0)).unwrap_or(0)),
        ..JobStatsWire::default()
    });
    let bps_bucket = stats
        .as_ref()
        .and_then(|s| s.download_bps)
        .map_or(0, |b| (b / 65_536.0) as u64);
    let peers = stats.as_ref().and_then(|s| s.peers).unwrap_or(0);
    let token = format!(
        "{}:{}:{}:{bps_bucket}:{peers}",
        job.id, job.phase, job.updated_ms
    );
    let wire = JobWire {
        id: Some(job.id),
        phase: Some(job.phase.to_string()),
        step: job.step,
        stats,
        error: job.error,
        ..JobWire::default()
    };
    (playable, Some(wire), token)
}

pub(crate) async fn handle_v1_progress(
    State(st): State<V1RouteState>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(resp) = require_v1_device(&st, &headers, None).await {
        return *resp;
    }
    let mut source_id = String::new();
    let mut seen_param: Option<String> = None;
    for (k, v) in url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()) {
        if k == "source_id" {
            source_id = v.trim().to_string();
        } else if k == "seen" && !v.trim().is_empty() {
            seen_param = Some(v.trim().to_string());
        }
    }
    let if_none_match = headers
        .get(IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(|s| strip_etag(s).to_string())
        .filter(|s| !s.is_empty());
    let wait_token = if_none_match.clone().or(seen_param);

    let mut rx = st.v1.requests.subscribe_events();
    let deadline = Instant::now() + PROGRESS_HOLD_MAX;
    loop {
        let (playable, job, token) = snapshot_progress(&st, &source_id).await;
        let unchanged = wait_token.as_deref() == Some(token.as_str());
        if !unchanged || st.v1.wait_limiter.is_closed() || Instant::now() >= deadline {
            let etag_hdr = HeaderValue::from_str(&format!("\"{token}\"")).ok();
            if unchanged && if_none_match.is_some() {
                let mut resp = StatusCode::NOT_MODIFIED.into_response();
                if let Some(h) = etag_hdr {
                    resp.headers_mut().insert(ETAG, h);
                }
                return resp;
            }
            let mut resp = Json(ProgressResponse {
                job,
                playable,
                token,
            })
            .into_response();
            if let Some(h) = etag_hdr {
                resp.headers_mut().insert(ETAG, h);
            }
            return resp;
        }
        let remain = deadline.saturating_duration_since(Instant::now());
        tokio::select! {
            _ = rx.changed() => {}
            () = tokio::time::sleep(PROGRESS_STATS_TICK.min(remain)) => {}
        }
    }
}

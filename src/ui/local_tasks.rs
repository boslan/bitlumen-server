#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Extension, Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use bytes::Bytes;
use futures_core::Stream;
use serde::Serialize;
use tokio::sync::mpsc;

use crate::auth::{normalize_info_hash, OwnerSurfaceVerified};
use crate::error::{ApiError, LocalErrorCode};
use crate::OwnerUiState;

const SSE_KEEPALIVE: Duration = Duration::from_secs(25);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LocalTaskDto {
    hash: String,
    title: String,
    size: i64,
    files: usize,
    active_jobs: usize,
    active_readers: u64,
    active_peers: i64,
    connected_seeders: i64,
    download_speed: f64,
    idle_sec: u64,
}

#[derive(Serialize)]
struct LocalTasksResponse {
    tasks: Vec<LocalTaskDto>,
}

struct ChannelStream(mpsc::Receiver<Bytes>);

impl Stream for ChannelStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx).map(|opt| opt.map(Ok))
    }
}

pub(crate) async fn handle_local_tasks_get(
    State(st): State<OwnerUiState>,
    owner_verified: Option<Extension<OwnerSurfaceVerified>>,
) -> Response {
    if !owner_verified.is_some_and(|Extension(v)| v.0) {
        return ApiError::Local(LocalErrorCode::Forbidden).into_response();
    }
    let tracked = st.v1.requests.list_tasks();
    let live = st.engine.list().await.unwrap_or_default();
    let mut by_hash: HashMap<String, _> = HashMap::new();
    for entry in live {
        by_hash.insert(entry.hash.to_ascii_lowercase(), entry);
    }
    let mut tasks = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for t in tracked {
        seen.insert(t.hash.clone());
        let eng = by_hash.remove(&t.hash);
        tasks.push(LocalTaskDto {
            hash: t.hash.clone(),
            title: eng
                .as_ref()
                .map(|e| {
                    if e.title.is_empty() {
                        e.name.clone()
                    } else {
                        e.title.clone()
                    }
                })
                .unwrap_or_else(|| t.hash.clone()),
            size: eng.as_ref().map_or(0, |e| e.torrent_size),
            files: eng.as_ref().map_or(0, |e| e.file_stats.len()),
            active_jobs: t.active_jobs,
            active_readers: eng.as_ref().map_or(0, |e| e.active_readers),
            active_peers: eng.as_ref().map_or(0, |e| e.active_peers),
            connected_seeders: eng.as_ref().map_or(0, |e| e.connected_seeders),
            download_speed: eng.as_ref().map_or(0.0, |e| e.download_speed),
            idle_sec: t.idle_sec,
        });
    }
    for (hash, e) in by_hash {
        if seen.contains(&hash) {
            continue;
        }
        tasks.push(LocalTaskDto {
            hash,
            title: if e.title.is_empty() { e.name } else { e.title },
            size: e.torrent_size,
            files: e.file_stats.len(),
            active_jobs: 0,
            active_readers: e.active_readers,
            active_peers: e.active_peers,
            connected_seeders: e.connected_seeders,
            download_speed: e.download_speed,
            idle_sec: 0,
        });
    }
    Json(LocalTasksResponse { tasks }).into_response()
}

pub(crate) async fn handle_local_task_delete(
    State(st): State<OwnerUiState>,
    owner_verified: Option<Extension<OwnerSurfaceVerified>>,
    Path(hash_raw): Path<String>,
) -> Response {
    if !owner_verified.is_some_and(|Extension(v)| v.0) {
        return ApiError::Local(LocalErrorCode::Forbidden).into_response();
    }
    let Some(hash) = normalize_info_hash(&hash_raw) else {
        return ApiError::Local(LocalErrorCode::TaskNotFound).into_response();
    };
    let removed = st
        .v1
        .requests
        .evict_task(&st.engine, &st.decoder, &hash)
        .await;
    if removed {
        StatusCode::NO_CONTENT.into_response()
    } else {
        ApiError::Local(LocalErrorCode::TaskNotFound).into_response()
    }
}

pub(crate) async fn handle_local_events(
    State(st): State<OwnerUiState>,
    owner_verified: Option<Extension<OwnerSurfaceVerified>>,
) -> Response {
    if !owner_verified.is_some_and(|Extension(v)| v.0) {
        return ApiError::Local(LocalErrorCode::Forbidden).into_response();
    }
    let (tx, rx) = mpsc::channel::<Bytes>(16);
    let mut shutdown_rx = st.shutdown_rx.clone();
    let mut req_rx = st.v1.requests.subscribe_events();
    let mut dev_rx = st.v1.subscribe_decisions();
    tokio::spawn(async move {
        if *shutdown_rx.borrow() {
            return;
        }
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                changed = req_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    if tx.send(Bytes::from_static(b"event: update\ndata: {\"kind\":\"tasks\"}\n\n")).await.is_err() {
                        break;
                    }
                }
                changed = dev_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    if tx.send(Bytes::from_static(b"event: update\ndata: {\"kind\":\"devices\"}\n\n")).await.is_err() {
                        break;
                    }
                }
                () = tokio::time::sleep(SSE_KEEPALIVE) => {
                    if tx.send(Bytes::from_static(b": keepalive\n\n")).await.is_err() {
                        break;
                    }
                }
            }
        }
    });
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    (
        StatusCode::OK,
        headers,
        Body::from_stream(ChannelStream(rx)),
    )
        .into_response()
}

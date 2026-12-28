#![forbid(unsafe_code)]

mod cache_sync;
mod ops;
mod prewarm;
mod settings;
mod status;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::header::{CONTENT_TYPE, RETRY_AFTER};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use prewarm::PrewarmEntry;
use serde_json::json;
use tokio::sync::{Mutex, Semaphore};

use crate::auth::normalize_info_hash;
use crate::db::BitlumenDb;
use crate::ffi::{BlStatus, Engine, FfiError};
use crate::net_guard::{NetGuard, NetGuardError, OriginKey};

pub(crate) use ops::TorrentMeta;
pub(crate) use settings::{
    engine_limits_from_settings, engine_startup_limits, redact_settings_json, RedactedSettingsDto,
};
pub(crate) use status::TorrentStatusDto;

const MAX_REVIVE_LOCKS: usize = 256;
const IDLE_THROTTLE_MS: u64 = 90_000;
const IDLE_THROTTLE_CONNS: i32 = 15;

#[derive(Debug)]
pub(crate) struct HttpError {
    pub(crate) status: StatusCode,
    pub(crate) message: String,
}

impl HttpError {
    pub(crate) fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    pub(crate) fn bad_request(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, msg)
    }

    pub(crate) fn not_found(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, msg)
    }

    pub(crate) fn warming_up(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, msg)
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        let body = json!({ "error": self.message }).to_string();
        if self.status == StatusCode::SERVICE_UNAVAILABLE {
            return (
                self.status,
                [
                    (CONTENT_TYPE, "application/json; charset=utf-8"),
                    (RETRY_AFTER, "2"),
                ],
                body,
            )
                .into_response();
        }
        (
            self.status,
            [(CONTENT_TYPE, "application/json; charset=utf-8")],
            body,
        )
            .into_response()
    }
}

impl From<platform_media::hls::HlsError> for HttpError {
    fn from(err: platform_media::hls::HlsError) -> Self {
        Self::new(err.status, err.message)
    }
}

impl From<FfiError> for HttpError {
    fn from(err: FfiError) -> Self {
        let status = match err.code {
            BlStatus::Invalid => StatusCode::BAD_REQUEST,
            BlStatus::NotFound => StatusCode::NOT_FOUND,
            BlStatus::Timeout => StatusCode::GATEWAY_TIMEOUT,
            BlStatus::Cancelled => StatusCode::REQUEST_TIMEOUT,
            BlStatus::Ok | BlStatus::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self::new(status, err.message)
    }
}

impl From<NetGuardError> for HttpError {
    fn from(err: NetGuardError) -> Self {
        match err {
            NetGuardError::Blocked(m) | NetGuardError::TooLarge(m) => {
                Self::new(StatusCode::BAD_REQUEST, m)
            }
            NetGuardError::HttpStatus(_, m) | NetGuardError::Request(m) => {
                Self::new(StatusCode::BAD_GATEWAY, m)
            }
        }
    }
}

pub(crate) type LocalOriginsFn = Arc<dyn Fn() -> Vec<OriginKey> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct TorrentManager {
    pub(crate) engine: Engine,
    pub(crate) db: BitlumenDb,
    pub(crate) net: NetGuard,
    revive_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    local_origins: Option<LocalOriginsFn>,
    last_activity_ms: Arc<StdMutex<HashMap<String, u64>>>,
    throttled: Arc<StdMutex<HashSet<String>>>,
    prewarm_sem: Arc<Semaphore>,
    prewarm_state: Arc<StdMutex<HashMap<String, PrewarmEntry>>>,
}

impl TorrentManager {
    pub(crate) fn new(engine: Engine, db: BitlumenDb, net: NetGuard) -> Self {
        Self {
            engine,
            db,
            net,
            revive_locks: Arc::new(Mutex::new(HashMap::new())),
            local_origins: None,
            last_activity_ms: Arc::new(StdMutex::new(HashMap::new())),
            throttled: Arc::new(StdMutex::new(HashSet::new())),
            prewarm_sem: Arc::new(Semaphore::new(3)),
            prewarm_state: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    pub(crate) fn with_local_origins(mut self, provider: LocalOriginsFn) -> Self {
        self.local_origins = Some(provider);
        self
    }

    fn allowed_local_origins(&self) -> Vec<OriginKey> {
        self.local_origins.as_ref().map_or_else(Vec::new, |f| f())
    }

    pub(crate) async fn note_activity(&self, raw_hash: &str) {
        let Some(hash) = normalize_info_hash(raw_hash) else {
            return;
        };
        let now_ms = now_epoch_ms();
        if let Ok(mut map) = self.last_activity_ms.lock() {
            map.insert(hash.clone(), now_ms);
        }
        let was_throttled = self
            .throttled
            .lock()
            .map(|mut set| set.remove(&hash))
            .unwrap_or(false);
        if was_throttled {
            let full = self.db.cached_settings().connections_limit.clamp(1, 1000) as i32;
            let _ = self.engine.set_torrent_max_connections(&hash, full).await;
        }
    }

    pub(crate) async fn run_maintenance_tick(&self) {
        let Ok(live_list) = self.engine.list().await else {
            return;
        };
        let now_ms = now_epoch_ms();
        let mut live_hashes = HashSet::with_capacity(live_list.len());

        for item in live_list {
            let Some(hash) = normalize_info_hash(&item.hash) else {
                continue;
            };
            live_hashes.insert(hash.clone());
            self.maintain_live_torrent(&hash, &item, now_ms).await;
        }

        if let Ok(mut map) = self.last_activity_ms.lock() {
            map.retain(|h, _| live_hashes.contains(h));
        }
        if let Ok(mut set) = self.throttled.lock() {
            set.retain(|h| live_hashes.contains(h));
        }
    }

    async fn maintain_live_torrent(
        &self,
        hash: &str,
        item: &crate::ffi::EngineTorrentStatus,
        now_ms: u64,
    ) {
        if item.active_peers > 0 || item.connected_seeders > 0 {
            if let Ok(exported_peers) = self.engine.export_peers(hash).await {
                let h = hash.to_string();
                let _ = self
                    .db
                    .run_blocking(move |db| db.save_peers(&h, &exported_peers))
                    .await;
            }
        }
        if !item.file_stats.is_empty() {
            let h = hash.to_string();
            let missing = self
                .db
                .run_blocking(move |db| Ok(db.has_missing_torrent_blob(&h)))
                .await
                .unwrap_or(false);
            if missing {
                if let Ok(blob) = self.engine.export_torrent(hash).await {
                    let h = hash.to_string();
                    let _ = self
                        .db
                        .run_blocking(move |db| db.save_torrent_blob(&h, &blob))
                        .await;
                }
            }
        }
        if item.active_readers > 0 {
            self.note_activity(hash).await;
            return;
        }
        let last_seen = self
            .last_activity_ms
            .lock()
            .map(|mut map| *map.entry(hash.to_string()).or_insert(now_ms))
            .unwrap_or(now_ms);
        if now_ms.saturating_sub(last_seen) > IDLE_THROTTLE_MS {
            let newly_throttled = self
                .throttled
                .lock()
                .map(|mut set| set.insert(hash.to_string()))
                .unwrap_or(false);
            if newly_throttled {
                let _ = self
                    .engine
                    .set_torrent_max_connections(hash, IDLE_THROTTLE_CONNS)
                    .await;
            }
        }
    }

    pub(crate) async fn file_path_for_index(&self, hash: &str, file_index: i64) -> Option<String> {
        let clean = normalize_info_hash(hash)?;
        if let Ok(live) = self.engine.get(&clean, 0, None).await {
            if let Some(found) = live.file_stats.into_iter().find(|f| f.id == file_index) {
                return Some(found.path);
            }
        }
        let h = clean.clone();
        self.db
            .run_blocking(move |db| db.get_torrent(&h))
            .await
            .ok()
            .flatten()
            .and_then(|kept| {
                kept.file_stats
                    .into_iter()
                    .find(|f| f.id == file_index)
                    .map(|f| f.path)
            })
    }

    pub(super) async fn lock_for_hash(&self, hash: &str) -> Arc<Mutex<()>> {
        let mut map = self.revive_locks.lock().await;
        if map.len() > MAX_REVIVE_LOCKS {
            map.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        map.entry(hash.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }
}

pub(super) fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

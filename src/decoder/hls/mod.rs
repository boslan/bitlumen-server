// A tokio guard in an `if let` / `match` scrutinee lives for the whole block (edition 2021);
// relocking the same map inside it deadlocks (`reuse_live_session`).
#![deny(clippy::significant_drop_in_scrutinee)]

pub(crate) mod demuxed;
mod lifecycle;
mod playlist;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Response, StatusCode};
pub(crate) use platform_media::hls::HlsConfig;
use platform_media::hls::{
    build_master_playlist, parse_segment_number, reuse_live_session, spawn_reaper_loop, FfmpegBins,
    HlsError, ReaperCfg, RemuxSession, SessionStartReceiver, StartingSessionGuard,
    KEEP_SEGMENTS_AHEAD,
};
use platform_media::keyframes::SegmentPlan;
use tokio::sync::{watch, Mutex};

use crate::db::BitlumenDb;
use crate::decoder::probe::StreamProber;
use crate::http_torrents::{HttpError, TorrentManager};
use crate::internal_stream::InternalStreamEndpoint;
use crate::types::{AudioOrdinal, FileIndex};

use self::playlist::{master_attrs_from_probe, serve_bytes, text_response};

pub(crate) const PROBE_WAIT_CAP: Duration = Duration::from_secs(8);

#[derive(Clone, Copy)]
pub(super) struct SessionKey<'a> {
    pub(super) hash: &'a str,
    pub(super) file_index: FileIndex,
    pub(super) audio_ordinal: AudioOrdinal,
    pub(super) sid: Option<&'a str>,
}

impl SessionKey<'_> {
    pub(super) fn clean_hash(&self) -> String {
        self.hash.to_ascii_lowercase()
    }

    pub(super) fn storage_key(&self) -> String {
        match self.sid.filter(|s| !s.is_empty()) {
            Some(sid) => format!(
                "{}:{}:{}:{sid}",
                self.clean_hash(),
                self.file_index,
                self.audio_ordinal
            ),
            None => format!(
                "{}:{}:{}",
                self.clean_hash(),
                self.file_index,
                self.audio_ordinal
            ),
        }
    }
}

pub(crate) struct HlsRuntimeOpts {
    pub(crate) internal: InternalStreamEndpoint,
    pub(crate) temp_root_dir: PathBuf,
    pub(crate) ffmpeg_bin: PathBuf,
    pub(crate) ffmpeg_dir: Option<PathBuf>,
    pub(crate) cfg: HlsConfig,
}

pub(crate) struct HlsResourceReq<'a> {
    pub(crate) method: &'a Method,
    pub(crate) hash: &'a str,
    pub(crate) resource: &'a str,
    pub(crate) file_index: FileIndex,
    pub(crate) audio_ordinal: AudioOrdinal,
    pub(crate) start_sec: i64,
    pub(crate) sid: Option<&'a str>,
    pub(crate) probe_wait: Option<Duration>,
}

#[derive(Clone)]
pub(crate) struct HlsManager {
    db: BitlumenDb,
    torrents: TorrentManager,
    prober: StreamProber,
    internal: InternalStreamEndpoint,
    ffmpeg_bin: PathBuf,
    ffmpeg_dir: Option<PathBuf>,
    cfg: HlsConfig,
    plans: Arc<Mutex<HashMap<String, Arc<SegmentPlan>>>>,
    sessions: Arc<Mutex<HashMap<String, Arc<RemuxSession>>>>,
    starting: Arc<StdMutex<HashMap<String, SessionStartReceiver>>>,
    generations: Arc<StdMutex<HashMap<String, u64>>>,
    shutdown_tx: watch::Sender<bool>,
    reaper_done: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
}

impl HlsManager {
    pub(crate) fn with_db(
        db: BitlumenDb,
        torrents: TorrentManager,
        prober: StreamProber,
        opts: HlsRuntimeOpts,
    ) -> Self {
        let sessions: Arc<Mutex<HashMap<String, Arc<RemuxSession>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = spawn_reaper_loop(ReaperCfg {
            sessions: sessions.clone(),
            cleanup_dir: Some(opts.temp_root_dir),
            idle_timeout: opts.cfg.idle_timeout,
            interval: opts.cfg.reaper_interval,
            shutdown_rx,
        });

        Self {
            db,
            torrents,
            prober,
            internal: opts.internal,
            ffmpeg_bin: opts.ffmpeg_bin,
            ffmpeg_dir: opts.ffmpeg_dir,
            cfg: opts.cfg,
            plans: Arc::new(Mutex::new(HashMap::new())),
            sessions,
            starting: Arc::new(StdMutex::new(HashMap::new())),
            generations: Arc::new(StdMutex::new(HashMap::new())),
            shutdown_tx,
            reaper_done: Arc::new(Mutex::new(Some(handle))),
        }
    }

    pub(crate) fn ffmpeg_bin(&self) -> &std::path::Path {
        &self.ffmpeg_bin
    }

    pub(crate) fn ffmpeg_dir(&self) -> Option<&std::path::Path> {
        self.ffmpeg_dir.as_deref()
    }

    pub(super) fn bins(&self) -> FfmpegBins<'_> {
        FfmpegBins {
            ffmpeg_bin: &self.ffmpeg_bin,
            ffmpeg_dir: self.ffmpeg_dir.as_deref(),
        }
    }

    pub(crate) fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    pub(crate) async fn shutdown_async(&self) {
        self.stop();
        let reaper = self.reaper_done.lock().await.take();
        if let Some(h) = reaper {
            let _ = h.await;
        }
    }

    pub(crate) async fn evict_hash(&self, hash: &str) {
        let clean = hash.trim().to_ascii_lowercase();
        if clean.is_empty() {
            return;
        }
        self.bump_generations_for_hash(&clean);
        let victims: Vec<Arc<RemuxSession>> = {
            let mut map = self.sessions.lock().await;
            let keys: Vec<String> = map
                .iter()
                .filter(|(_, sess)| sess.input.id.eq_ignore_ascii_case(&clean))
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter().filter_map(|k| map.remove(&k)).collect()
        };
        for sess in victims {
            platform_media::hls::kill_session(&sess).await;
        }
    }

    pub(crate) async fn handle_resource_with_suffix(
        &self,
        req: HlsResourceReq<'_>,
        extra_query: Option<&str>,
    ) -> Result<Response<Body>, HttpError> {
        let mut query_suffix = format!("index={}&audio={}", req.file_index, req.audio_ordinal);
        if let Some(sid) = req.sid.filter(|s| !s.is_empty()) {
            use std::fmt::Write as _;
            let _ = write!(query_suffix, "&sid={sid}");
        }
        if let Some(extra) = extra_query.filter(|s| !s.is_empty()) {
            use std::fmt::Write as _;
            let _ = write!(query_suffix, "&{extra}");
        }
        let key = SessionKey {
            hash: req.hash,
            file_index: req.file_index,
            audio_ordinal: req.audio_ordinal,
            sid: req.sid,
        };

        if req.resource == "master.m3u8" {
            return self.serve_master_playlist(&req, key, &query_suffix).await;
        }
        if req.resource == "stream.m3u8" {
            if *req.method == Method::HEAD {
                let storage_key = key.storage_key();
                let plan =
                    if let Some(live) = reuse_live_session(&self.sessions, &storage_key).await {
                        live.touch();
                        live.plan.clone()
                    } else {
                        self.head_vod_plan(key, req.start_sec).await?
                    };
                return text_response(
                    req.method,
                    plan.render_vod_playlist(&query_suffix),
                    "application/vnd.apple.mpegurl; charset=utf-8",
                    "no-cache",
                );
            }
            let session = self.start_or_reuse_session(key, req.start_sec).await?;
            session.touch();
            return text_response(
                req.method,
                session.plan.render_vod_playlist(&query_suffix),
                "application/vnd.apple.mpegurl; charset=utf-8",
                "no-cache",
            );
        }
        if req.resource == "init.mp4" {
            let session = self.start_or_reuse_session(key, req.start_sec).await?;
            let init_bytes = self.ensure_init_ready(&session).await?;
            session.touch();
            return serve_bytes(req.method, init_bytes, "video/mp4");
        }
        if let Some(seg_num) = parse_segment_number(req.resource) {
            let session = self.start_or_reuse_session(key, req.start_sec).await?;
            if seg_num < 0 || (seg_num as usize) >= session.plan.segments.len() {
                return Err(HttpError::not_found("Segment out of range"));
            }
            let seg_bytes = self
                .ensure_segment_ready(&session, seg_num as usize)
                .await?;
            session.touch();
            session
                .store
                .prune_window(seg_num, self.cfg.keep_segments_behind, KEEP_SEGMENTS_AHEAD);
            return serve_bytes(req.method, seg_bytes, "video/iso.segment");
        }

        Err(HttpError::not_found("Unknown HLS resource"))
    }

    async fn serve_master_playlist(
        &self,
        req: &HlsResourceReq<'_>,
        key: SessionKey<'_>,
        query_suffix: &str,
    ) -> Result<Response<Body>, HttpError> {
        let probe_opt = if *req.method == Method::HEAD {
            let _ = self.torrents.get_status(req.hash).await?;
            let cached = self.prober.get_cached_async(req.hash, req.file_index).await;
            if let Some(codec) = cached
                .as_ref()
                .and_then(|p| p.unsupported_hls_video_codec())
            {
                return Err(HttpError::new(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    format!("HLS fMP4 remux does not support video codec: {codec}"),
                ));
            }
            cached
        } else {
            self.torrents.ensure_in_engine(req.hash).await?;
            let probe = self
                .prober
                .probe_within(
                    req.hash,
                    req.file_index,
                    req.probe_wait.unwrap_or(PROBE_WAIT_CAP),
                )
                .await?;
            if let Some(codec) = probe.unsupported_hls_video_codec() {
                return Err(HttpError::new(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    format!("HLS fMP4 remux does not support video codec: {codec}"),
                ));
            }
            let mgr = self.clone();
            let hash_owned = key.hash.to_string();
            let sid_owned = key.sid.map(str::to_string);
            let (file_index, audio_ordinal, start_sec) =
                (key.file_index, key.audio_ordinal, req.start_sec);
            tokio::spawn(async move {
                let owned_key = SessionKey {
                    hash: &hash_owned,
                    file_index,
                    audio_ordinal,
                    sid: sid_owned.as_deref(),
                };
                let _ = mgr.start_or_reuse_session(owned_key, start_sec).await;
            });
            Some(probe)
        };
        let attrs = probe_opt
            .as_ref()
            .map_or_else(Default::default, master_attrs_from_probe);
        let playlist = build_master_playlist(&format!("stream.m3u8?{query_suffix}"), attrs);
        text_response(
            req.method,
            playlist,
            "application/vnd.apple.mpegurl; charset=utf-8",
            "no-cache",
        )
    }

    async fn start_or_reuse_session(
        &self,
        key: SessionKey<'_>,
        start_sec: i64,
    ) -> Result<Arc<RemuxSession>, HttpError> {
        let storage_key = key.storage_key();
        if let Some(live) = reuse_live_session(&self.sessions, &storage_key).await {
            return Ok(live);
        }

        let mut rx = {
            let mut map = self.starting.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing_rx) = map.get(&storage_key) {
                existing_rx.clone()
            } else {
                let (tx, rx) = watch::channel(None);
                map.insert(storage_key.clone(), rx.clone());
                let mgr = self.clone();
                let key_clone = storage_key.clone();
                let hash_clone = key.clean_hash();
                let sid_clone = key.sid.map(str::to_string);
                let (file_index, audio_ordinal) = (key.file_index, key.audio_ordinal);
                let guard = StartingSessionGuard {
                    key: storage_key,
                    starting: self.starting.clone(),
                    tx,
                    completed: false,
                };
                tokio::spawn(async move {
                    let owned_key = SessionKey {
                        hash: &hash_clone,
                        file_index,
                        audio_ordinal,
                        sid: sid_clone.as_deref(),
                    };
                    let res = mgr
                        .spawn_session(&key_clone, owned_key, start_sec)
                        .await
                        .map_err(|e| (e.status, e.message));
                    guard.complete(res);
                });
                rx
            }
        };

        loop {
            let done = rx.borrow().clone();
            if let Some(res) = done {
                return res.map_err(|(status, msg)| HttpError::new(status, msg));
            }
            if rx.changed().await.is_err() {
                return Err(HttpError::new(
                    StatusCode::BAD_GATEWAY,
                    "HLS session startup failed",
                ));
            }
        }
    }
}

pub(super) fn error_from_hls(err: HlsError) -> HttpError {
    HttpError::new(err.status, err.message)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn default_hls_waits_accommodate_4k_piece_downloads() {
        let cfg = HlsConfig::default();
        assert!(cfg.first_segment_wait >= Duration::from_secs(15));
        assert!(cfg.segment_wait >= Duration::from_secs(25));
    }

    #[test]
    fn session_key_isolates_sid_when_present_and_preserves_legacy_key() {
        let base = SessionKey {
            hash: "ABCDEF0123456789ABCDEF0123456789ABCDEF01",
            file_index: FileIndex::FIRST,
            audio_ordinal: AudioOrdinal::FIRST,
            sid: None,
        };
        let viewer_a = SessionKey {
            sid: Some("tv-a"),
            ..base
        };
        let viewer_b = SessionKey {
            sid: Some("tv-b"),
            ..base
        };
        assert_eq!(
            base.storage_key(),
            "abcdef0123456789abcdef0123456789abcdef01:1:0"
        );
        assert_ne!(viewer_a.storage_key(), viewer_b.storage_key());
    }
}

use axum::http::StatusCode;

use crate::auth::{extract_info_hash, normalize_info_hash};
use crate::db::KeptTorrent;
use crate::ffi::{BlStatus, CancelFlag, EngineTorrentStatus};
use crate::net_guard::FetchedTorrent;
use crate::types::is_http_or_https;

use super::status::{build_kept_entry, merge_status, KeptPatch, TorrentStatusDto};
use super::{HttpError, TorrentManager};

#[derive(Default, Clone, Copy)]
pub(crate) struct TorrentMeta<'a> {
    pub(crate) title: Option<&'a str>,
    pub(crate) poster: Option<&'a str>,
    pub(crate) category: Option<&'a str>,
    pub(crate) data: Option<&'a str>,
}

pub(crate) struct AddTorrentReq<'a> {
    pub(crate) link: &'a str,
    pub(crate) fallback_magnet: Option<&'a str>,
    pub(crate) meta: TorrentMeta<'a>,
    pub(crate) save_to_db: bool,
}

struct SaveKeptReq<'a> {
    hash: &'a str,
    live: &'a EngineTorrentStatus,
    patch: KeptPatch<'a>,
    save_to_db: bool,
}

impl TorrentManager {
    pub(crate) async fn add(
        &self,
        link: &str,
        meta: TorrentMeta<'_>,
        save_to_db: bool,
    ) -> Result<TorrentStatusDto, HttpError> {
        self.add_with_fallback(AddTorrentReq {
            link,
            fallback_magnet: None,
            meta,
            save_to_db,
        })
        .await
    }

    pub(crate) async fn add_with_fallback(
        &self,
        req: AddTorrentReq<'_>,
    ) -> Result<TorrentStatusDto, HttpError> {
        let raw_link = req.link.trim();
        let fallback = req
            .fallback_magnet
            .map(str::trim)
            .filter(|s| s.starts_with("magnet:"));
        if raw_link.is_empty() {
            if let Some(m) = fallback {
                return Box::pin(self.add_with_fallback(AddTorrentReq {
                    link: m,
                    fallback_magnet: None,
                    meta: req.meta,
                    save_to_db: req.save_to_db,
                }))
                .await;
            }
            return Err(HttpError::bad_request("Missing torrent link"));
        }

        let title_str = req.meta.title.unwrap_or("");
        let (live, resolved_link, downloaded_bytes) = if is_http_or_https(raw_link) {
            self.add_http_link(raw_link, title_str, fallback).await?
        } else {
            let (live, cached_blob) = self.add_link_using_cache(raw_link, title_str).await?;
            (live, raw_link.to_string(), cached_blob)
        };

        let hash = normalize_info_hash(&live.hash).ok_or_else(|| {
            HttpError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Engine returned invalid hash",
            )
        })?;
        self.note_activity(&hash).await;
        self.feed_cached_peers(&hash).await;
        if !live.file_stats.is_empty() {
            if live.active_readers == 0 {
                self.spawn_main_video_prewarm(&hash, &live.file_stats);
            }
        } else {
            self.spawn_metadata_capture(hash.clone());
        }

        let kept = self
            .save_kept_if_needed(SaveKeptReq {
                hash: &hash,
                live: &live,
                patch: KeptPatch {
                    link: Some(&resolved_link),
                    meta: req.meta,
                    torrent_bytes: downloaded_bytes,
                },
                save_to_db: req.save_to_db,
            })
            .await?;

        Ok(merge_status(Some(&live), kept.as_ref()))
    }

    async fn add_http_link(
        &self,
        raw_link: &str,
        title_str: &str,
        fallback: Option<&str>,
    ) -> Result<(EngineTorrentStatus, String, Option<Vec<u8>>), HttpError> {
        let allowed = self.allowed_local_origins();
        match self
            .net
            .fetch_torrent_or_magnet_with_origins(raw_link, &allowed)
            .await
        {
            Ok(FetchedTorrent::Magnet(m)) => {
                let (live, cached_blob) = self.add_link_using_cache(&m, title_str).await?;
                Ok((live, m, cached_blob))
            }
            Ok(FetchedTorrent::Bytes(bytes)) => match self.engine.upload(&bytes, title_str).await {
                Ok(live) => {
                    let link = if let Some(h) = normalize_info_hash(&live.hash) {
                        self.cache_info_blob(&h, &bytes).await;
                        format!("magnet:?xt=urn:btih:{h}")
                    } else {
                        raw_link.to_string()
                    };
                    Ok((live, link, Some(bytes)))
                }
                Err(err) => {
                    self.fallback_magnet_or_err(fallback, title_str, err.into())
                        .await
                }
            },
            Err(err) => {
                self.fallback_magnet_or_err(fallback, title_str, err.into())
                    .await
            }
        }
    }

    async fn fallback_magnet_or_err(
        &self,
        fallback: Option<&str>,
        title_str: &str,
        err: HttpError,
    ) -> Result<(EngineTorrentStatus, String, Option<Vec<u8>>), HttpError> {
        if let Some(m) = fallback {
            let (live, cached_blob) = self.add_link_using_cache(m, title_str).await?;
            return Ok((live, m.to_string(), cached_blob));
        }
        Err(err)
    }

    #[cfg(test)]
    pub(crate) async fn upload(
        &self,
        torrent_bytes: Vec<u8>,
        meta: TorrentMeta<'_>,
        save_to_db: bool,
    ) -> Result<TorrentStatusDto, HttpError> {
        if torrent_bytes.is_empty() {
            return Err(HttpError::bad_request("Missing torrent file part"));
        }
        let live = self
            .engine
            .upload(&torrent_bytes, meta.title.unwrap_or(""))
            .await?;
        let hash = normalize_info_hash(&live.hash).ok_or_else(|| {
            HttpError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Engine returned invalid hash",
            )
        })?;
        self.note_activity(&hash).await;
        self.cache_info_blob(&hash, &torrent_bytes).await;
        self.feed_cached_peers(&hash).await;
        if !live.file_stats.is_empty() && live.active_readers == 0 {
            self.spawn_main_video_prewarm(&hash, &live.file_stats);
        }

        let magnet = format!("magnet:?xt=urn:btih:{hash}");
        let kept = self
            .save_kept_if_needed(SaveKeptReq {
                hash: &hash,
                live: &live,
                patch: KeptPatch {
                    link: Some(&magnet),
                    meta,
                    torrent_bytes: Some(torrent_bytes),
                },
                save_to_db,
            })
            .await?;

        Ok(merge_status(Some(&live), kept.as_ref()))
    }

    async fn save_kept_if_needed(
        &self,
        req: SaveKeptReq<'_>,
    ) -> Result<Option<KeptTorrent>, HttpError> {
        let h = req.hash.to_string();
        let existing = self
            .db
            .run_blocking(move |db| db.get_torrent(&h))
            .await
            .ok()
            .flatten();
        if !req.save_to_db && existing.is_none() {
            return Ok(None);
        }
        let entry = build_kept_entry(req.hash, req.live, existing.as_ref(), req.patch);
        let entry_to_save = entry.clone();
        self.db
            .run_blocking(move |db| db.upsert_torrent(&entry_to_save))
            .await
            .map_err(|e| HttpError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if !entry.file_stats.is_empty() && entry.torrent_bytes.is_none() {
            let h_check = req.hash.to_string();
            let missing = self
                .db
                .run_blocking(move |db| Ok(db.has_missing_torrent_blob(&h_check)))
                .await
                .unwrap_or(false);
            if missing {
                self.spawn_blob_backfill(req.hash.to_string());
            }
        }
        Ok(Some(entry))
    }

    pub(crate) async fn ensure_in_engine(&self, link_or_hash: &str) -> Result<String, HttpError> {
        let trimmed = link_or_hash.trim();
        if trimmed.is_empty() {
            return Err(HttpError::bad_request("Missing torrent link"));
        }
        if is_http_or_https(trimmed) {
            let status = self.add(trimmed, TorrentMeta::default(), false).await?;
            return if status.hash.is_empty() {
                Err(HttpError::bad_request("Missing torrent hash"))
            } else {
                Ok(status.hash)
            };
        }

        let Some(hash) = extract_info_hash(trimmed) else {
            return Err(HttpError::bad_request("Invalid torrent link or infohash"));
        };
        self.note_activity(&hash).await;

        match self.engine.get(&hash, 0, None).await {
            Ok(_) => return Ok(hash),
            Err(e) if e.code == BlStatus::NotFound => {}
            Err(e) => return Err(e.into()),
        }

        let h = hash.clone();
        if let Some(kept) = self
            .db
            .run_blocking(move |db| db.get_torrent(&h))
            .await
            .ok()
            .flatten()
        {
            let _ = self.revive_kept(&kept, 0, None).await?;
            return Ok(hash);
        }

        let (live, _) = self.add_link_using_cache(trimmed, "").await?;
        self.feed_cached_peers(&hash).await;
        if live.file_stats.is_empty() {
            self.spawn_metadata_capture(hash.clone());
        }
        Ok(hash)
    }

    pub(super) async fn revive_kept(
        &self,
        kept: &KeptTorrent,
        wait_ms: i64,
        cancel: Option<&CancelFlag>,
    ) -> Result<Option<EngineTorrentStatus>, HttpError> {
        let lock = self.lock_for_hash(&kept.hash).await;
        let _guard = lock.lock().await;

        if let Ok(live) = self.engine.get(&kept.hash, wait_ms, cancel.cloned()).await {
            return Ok(Some(live));
        }

        let stored_blob = if let Some(bytes) = kept.torrent_bytes.as_deref() {
            (!bytes.is_empty()).then(|| bytes.to_vec())
        } else {
            let h = kept.hash.clone();
            self.db
                .run_blocking(move |db| db.get_torrent_blob(&h))
                .await
                .ok()
                .flatten()
        };
        let added = match stored_blob.as_deref() {
            Some(bytes) if !bytes.is_empty() => self.engine.upload(bytes, &kept.title).await?,
            _ => {
                let link = if kept.link.trim().is_empty() {
                    kept.hash.as_str()
                } else {
                    kept.link.as_str()
                };
                self.add_link_using_cache(link, &kept.title).await?.0
            }
        };
        self.feed_cached_peers(&kept.hash).await;

        if wait_ms > 0 {
            if let Ok(waited) = self.engine.get(&kept.hash, wait_ms, cancel.cloned()).await {
                return Ok(Some(waited));
            }
        }
        Ok(Some(added))
    }
}

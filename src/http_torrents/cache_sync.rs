use crate::auth::extract_info_hash;
use crate::auth::normalize_info_hash;
use crate::ffi::EngineTorrentStatus;

use super::status::{build_kept_entry, KeptPatch};
use super::{HttpError, TorrentManager};

impl TorrentManager {
    pub(super) async fn feed_cached_peers(&self, hash: &str) {
        let h = hash.to_string();
        if let Ok(peers) = self
            .db
            .run_blocking(move |db| db.load_fresh_peers(&h, 86_400, 64))
            .await
        {
            if !peers.is_empty() {
                let _ = self.engine.connect_peers(hash, &peers).await;
            }
        }
    }

    pub(super) async fn cache_info_blob(&self, hash: &str, blob: &[u8]) {
        if blob.is_empty() {
            return;
        }
        let h = hash.to_string();
        let bytes = blob.to_vec();
        let _ = self
            .db
            .run_blocking(move |db| {
                db.save_info_cache(&h, &bytes)?;
                let _ = db.save_torrent_blob(&h, &bytes);
                Ok(())
            })
            .await;
    }

    pub(super) async fn add_link_using_cache(
        &self,
        raw_link: &str,
        title_str: &str,
    ) -> Result<(EngineTorrentStatus, Option<Vec<u8>>), HttpError> {
        let trimmed = raw_link.trim();
        if let Some(hash) = extract_info_hash(trimmed) {
            let h = hash.clone();
            let cached_blob = self
                .db
                .run_blocking(move |db| {
                    if let Some(blob) = db.load_info_cache(&h)? {
                        return Ok(Some(blob));
                    }
                    db.get_torrent_blob(&h)
                })
                .await
                .ok()
                .flatten();
            if let Some(blob) = cached_blob {
                if let Ok(live) = self.engine.upload(&blob, title_str).await {
                    if trimmed.starts_with("magnet:") && trimmed.contains("tr=") {
                        let _ = self.engine.add(trimmed, title_str).await;
                    }
                    return Ok((live, Some(blob)));
                }
            }
        }

        let engine_link = normalize_info_hash(trimmed).unwrap_or_else(|| trimmed.to_string());
        let live = self.engine.add(&engine_link, title_str).await?;
        Ok((live, None))
    }

    pub(super) fn spawn_blob_backfill(&self, hash: String) {
        let mgr = self.clone();
        tokio::spawn(async move {
            if let Ok(blob) = mgr.engine.export_torrent(&hash).await {
                mgr.cache_info_blob(&hash, &blob).await;
            }
        });
    }

    pub(super) fn spawn_metadata_capture(&self, hash: String) {
        let mgr = self.clone();
        tokio::spawn(async move {
            let Ok(live) = mgr.engine.get(&hash, 60_000, None).await else {
                return;
            };
            if live.file_stats.is_empty() {
                return;
            }
            if live.active_readers == 0 {
                mgr.spawn_main_video_prewarm(&hash, &live.file_stats);
            }
            if let Ok(peers) = mgr.engine.export_peers(&hash).await {
                if !peers.is_empty() {
                    let h = hash.clone();
                    let _ = mgr.db.run_blocking(move |d| d.save_peers(&h, &peers)).await;
                }
            }
            let blob = match mgr.engine.export_torrent(&hash).await {
                Ok(b) if !b.is_empty() => {
                    mgr.cache_info_blob(&hash, &b).await;
                    Some(b)
                }
                _ => None,
            };

            let h_read = hash.clone();
            let h_check = hash.clone();
            let Ok((Some(existing), missing_blob)) = mgr
                .db
                .run_blocking(move |d| {
                    Ok((
                        d.get_torrent(&h_read)?,
                        d.has_missing_torrent_blob(&h_check),
                    ))
                })
                .await
            else {
                return;
            };
            let updated = build_kept_entry(
                &hash,
                &live,
                Some(&existing),
                KeptPatch {
                    torrent_bytes: if missing_blob { blob } else { None },
                    ..Default::default()
                },
            );
            let _ = mgr
                .db
                .run_blocking(move |d| d.upsert_torrent(&updated))
                .await;
        });
    }
}

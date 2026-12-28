use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::StatusCode;
use serde::Serialize;

use crate::auth::normalize_info_hash;
use crate::db::KeptTorrent;
use crate::ffi::{BlStatus, CancelFlag, CancelOnDrop, EngineTorrentStatus};
use crate::types::TorrentFileStat;

use super::ops::TorrentMeta;
use super::{HttpError, TorrentManager};

#[derive(Debug, Clone, Serialize)]
pub(crate) struct TorrentStatusDto {
    pub(crate) hash: String,
    pub(crate) title: String,
    pub(crate) name: String,
    pub(crate) torrent_size: i64,
    pub(crate) timestamp: i64,
    pub(crate) stat: i64,
    pub(crate) stat_string: String,
    pub(crate) loaded_size: i64,
    pub(crate) preloaded_bytes: i64,
    pub(crate) download_speed: f64,
    pub(crate) upload_speed: f64,
    pub(crate) total_peers: i64,
    pub(crate) active_peers: i64,
    pub(crate) connected_seeders: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) active_readers: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) file_stats: Vec<TorrentFileStat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) poster: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) data: Option<String>,
}

#[derive(Default)]
pub(super) struct KeptPatch<'a> {
    pub(super) link: Option<&'a str>,
    pub(super) meta: TorrentMeta<'a>,
    pub(super) torrent_bytes: Option<Vec<u8>>,
}

impl TorrentManager {
    pub(crate) async fn get_status(&self, raw_hash: &str) -> Result<TorrentStatusDto, HttpError> {
        let hash = normalize_info_hash(raw_hash)
            .ok_or_else(|| HttpError::not_found("Torrent not found"))?;
        let live = match self.engine.get(&hash, 0, None).await {
            Ok(v) => Some(v),
            Err(e) if e.code == BlStatus::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let h = hash.clone();
        let kept = self
            .db
            .run_blocking(move |db| db.get_torrent(&h))
            .await
            .ok()
            .flatten();
        if live.is_none() && kept.is_none() {
            return Err(HttpError::not_found("Torrent not found"));
        }
        Ok(merge_status(live.as_ref(), kept.as_ref()))
    }

    pub(crate) async fn list_statuses(&self) -> Result<Vec<TorrentStatusDto>, HttpError> {
        let live_list = self.engine.list().await?;
        let kept_list = self
            .db
            .run_blocking(|db| db.list_torrents())
            .await
            .map_err(|e| HttpError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

        let mut live_by_hash = HashMap::with_capacity(live_list.len());
        for item in live_list {
            if let Some(h) = normalize_info_hash(&item.hash) {
                live_by_hash.insert(h, item);
            }
        }

        let mut merged_by_hash: HashMap<String, TorrentStatusDto> = HashMap::new();
        for kept in &kept_list {
            let live = live_by_hash.get(&kept.hash);
            merged_by_hash.insert(kept.hash.clone(), merge_status(live, Some(kept)));
        }
        for (hash, live) in live_by_hash {
            merged_by_hash
                .entry(hash)
                .or_insert_with(|| merge_status(Some(&live), None));
        }

        let mut out: Vec<TorrentStatusDto> = merged_by_hash.into_values().collect();
        out.sort_by(|a, b| {
            b.timestamp
                .cmp(&a.timestamp)
                .then_with(|| b.title.cmp(&a.title))
        });
        Ok(out)
    }

    pub(crate) async fn activate_and_get(
        &self,
        raw_hash: &str,
        wait_ms: Option<i64>,
    ) -> Result<TorrentStatusDto, HttpError> {
        let hash = normalize_info_hash(raw_hash)
            .ok_or_else(|| HttpError::not_found("Torrent not found"))?;
        let wait = wait_ms.unwrap_or(0).clamp(0, 90_000);
        // Cancel blocked C++ metadata waits immediately if the HTTP client disconnects.
        let cancel_flag = CancelFlag::new();
        let _cancel_guard = CancelOnDrop::new(cancel_flag.clone());
        let mut live = match self
            .engine
            .get(&hash, wait, Some(cancel_flag.clone()))
            .await
        {
            Ok(v) => Some(v),
            Err(e) if e.code == BlStatus::NotFound => None,
            Err(e) => return Err(e.into()),
        };

        let h = hash.clone();
        let mut kept = self
            .db
            .run_blocking(move |db| db.get_torrent(&h))
            .await
            .ok()
            .flatten();
        let mut was_revived = false;
        if live.is_none() {
            if let Some(ref k) = kept {
                live = self.revive_kept(k, wait, Some(&cancel_flag)).await?;
                was_revived = live.is_some();
            }
        }

        if live.is_none() && kept.is_none() {
            return Err(HttpError::not_found("Torrent not found"));
        }

        self.note_activity(&hash).await;
        if was_revived {
            if let Some(ref l) = live {
                if !l.file_stats.is_empty() && l.active_readers == 0 {
                    self.spawn_main_video_prewarm(&hash, &l.file_stats);
                }
            }
        }
        if let (Some(ref l), Some(ref k)) = (&live, &kept) {
            if k.file_stats.is_empty() && !l.file_stats.is_empty() {
                let updated = build_kept_entry(&hash, l, Some(k), KeptPatch::default());
                let to_save = updated.clone();
                let _ = self
                    .db
                    .run_blocking(move |db| db.upsert_torrent(&to_save))
                    .await;
                kept = Some(updated);
            }
        }

        Ok(merge_status(live.as_ref(), kept.as_ref()))
    }
}

pub(super) fn build_kept_entry(
    hash: &str,
    live: &EngineTorrentStatus,
    existing: Option<&KeptTorrent>,
    patch: KeptPatch<'_>,
) -> KeptTorrent {
    let live_name = live.name.as_str();
    let live_title = live.title.as_str();
    let title = patch
        .meta
        .title
        .filter(|s| !s.is_empty())
        .or_else(|| existing.map(|e| e.title.as_str()).filter(|s| !s.is_empty()))
        .or(Some(live_title).filter(|s| !s.is_empty()))
        .or(Some(live_name).filter(|s| !s.is_empty()))
        .unwrap_or(hash)
        .to_string();

    let name = if !live_name.is_empty() {
        live_name.to_string()
    } else if let Some(e) = existing.filter(|e| !e.name.is_empty()) {
        e.name.clone()
    } else {
        title.clone()
    };

    let link = patch
        .link
        .filter(|s| !s.is_empty())
        .or_else(|| existing.map(|e| e.link.as_str()).filter(|s| !s.is_empty()))
        .unwrap_or(hash)
        .to_string();

    let file_stats = if !live.file_stats.is_empty() {
        live.file_stats.clone()
    } else {
        existing.map(|e| e.file_stats.clone()).unwrap_or_default()
    };

    let torrent_size = if live.torrent_size > 0 {
        live.torrent_size
    } else {
        existing.map(|e| e.torrent_size).unwrap_or(0)
    };

    let timestamp = existing
        .map(|e| e.timestamp)
        .filter(|&t| t > 0)
        .or(Some(live.timestamp).filter(|&t| t > 0))
        .unwrap_or_else(now_unix_sec);

    KeptTorrent {
        hash: hash.to_string(),
        title,
        name,
        link,
        poster: patch
            .meta
            .poster
            .map(str::to_string)
            .unwrap_or_else(|| existing.map(|e| e.poster.clone()).unwrap_or_default()),
        category: patch
            .meta
            .category
            .map(str::to_string)
            .unwrap_or_else(|| existing.map(|e| e.category.clone()).unwrap_or_default()),
        data: patch
            .meta
            .data
            .map(str::to_string)
            .unwrap_or_else(|| existing.map(|e| e.data.clone()).unwrap_or_default()),
        torrent_bytes: patch.torrent_bytes,
        file_stats,
        torrent_size,
        timestamp,
    }
}

pub(super) fn merge_status(
    live: Option<&EngineTorrentStatus>,
    kept: Option<&KeptTorrent>,
) -> TorrentStatusDto {
    let hash = live
        .map(|v| v.hash.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| kept.map(|k| k.hash.as_str()))
        .unwrap_or("");
    let live_title = live.map(|v| v.title.as_str()).unwrap_or("");
    let live_name = live.map(|v| v.name.as_str()).unwrap_or("");
    let title = kept
        .map(|k| k.title.as_str())
        .filter(|s| !s.is_empty())
        .or(Some(live_title).filter(|s| !s.is_empty()))
        .or_else(|| kept.map(|k| k.name.as_str()).filter(|s| !s.is_empty()))
        .or(Some(live_name).filter(|s| !s.is_empty()))
        .unwrap_or(hash);
    let name = Some(live_name)
        .filter(|s| !s.is_empty())
        .or_else(|| kept.map(|k| k.name.as_str()).filter(|s| !s.is_empty()))
        .unwrap_or(title);
    let file_stats = match live {
        Some(l) => l.file_stats.clone(),
        None => kept.map(|k| k.file_stats.clone()).unwrap_or_default(),
    };
    let live_size = live.map(|v| v.torrent_size).unwrap_or(0);
    let torrent_size = if live_size > 0 {
        live_size
    } else {
        kept.map(|k| k.torrent_size).unwrap_or(0)
    };
    let timestamp = kept
        .map(|k| k.timestamp)
        .filter(|&t| t > 0)
        .or_else(|| live.map(|v| v.timestamp).filter(|&t| t > 0))
        .unwrap_or_else(now_unix_sec);
    let stat_string = live
        .map(|v| v.stat_string.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(if live.is_some() {
            "Torrent working"
        } else {
            "Torrent in db"
        });
    let loaded_size = live
        .map(EngineTorrentStatus::effective_loaded_bytes)
        .unwrap_or(0);
    let preloaded_bytes = live
        .map(|v| v.preloaded_bytes)
        .filter(|&n| n > 0)
        .unwrap_or(loaded_size);

    TorrentStatusDto {
        hash: hash.to_string(),
        title: title.to_string(),
        name: name.to_string(),
        torrent_size,
        timestamp,
        stat: live.map(|v| v.stat).unwrap_or(5),
        stat_string: stat_string.to_string(),
        loaded_size,
        preloaded_bytes,
        download_speed: live.map(|v| v.download_speed).unwrap_or(0.0),
        upload_speed: live.map(|v| v.upload_speed).unwrap_or(0.0),
        total_peers: live.map(|v| v.total_peers).unwrap_or(0),
        active_peers: live.map(|v| v.active_peers).unwrap_or(0),
        connected_seeders: live.map(|v| v.connected_seeders).unwrap_or(0),
        active_readers: live
            .filter(|v| v.active_readers > 0)
            .map(|v| v.active_readers),
        file_stats,
        poster: kept.and_then(|k| (!k.poster.is_empty()).then(|| k.poster.clone())),
        category: kept.and_then(|k| (!k.category.is_empty()).then(|| k.category.clone())),
        data: kept.and_then(|k| (!k.data.is_empty()).then(|| k.data.clone())),
    }
}

fn now_unix_sec() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::types::TorrentFileStat;

    #[test]
    fn merge_status_derives_loaded_and_preloaded_bytes_from_engine_counters() {
        let live = EngineTorrentStatus {
            hash: "09ee2ba69e61709ef60d9f014fa1e855eae17acf".to_string(),
            title: "Sample Movie".to_string(),
            torrent_size: 2_000_000_000,
            bytes_read_useful_data: 125_000_000,
            bytes_read_data: 130_000_000,
            download_speed: 1_500_000.0,
            ..Default::default()
        };
        let merged = merge_status(Some(&live), None);
        assert_eq!(merged.loaded_size, 125_000_000);
        assert_eq!(merged.preloaded_bytes, 125_000_000);

        // Clamps to torrent_size if downloaded counter exceeds file size.
        let capped_live = EngineTorrentStatus {
            hash: "09ee2ba69e61709ef60d9f014fa1e855eae17acf".to_string(),
            torrent_size: 500,
            bytes_read_useful_data: 900,
            ..Default::default()
        };
        let capped = merge_status(Some(&capped_live), None);
        assert_eq!(capped.loaded_size, 500);
        assert_eq!(capped.preloaded_bytes, 500);
    }

    #[test]
    fn merge_status_uses_live_file_stats_even_when_empty_and_falls_back_when_offline() {
        let kept = KeptTorrent {
            hash: "09ee2ba69e61709ef60d9f014fa1e855eae17acf".to_string(),
            title: "Sample".to_string(),
            name: "Sample".to_string(),
            link: String::new(),
            poster: String::new(),
            category: String::new(),
            data: String::new(),
            torrent_bytes: None,
            file_stats: vec![TorrentFileStat {
                id: 1,
                path: "movie.mkv".to_string(),
                length: 1_000_000,
            }],
            torrent_size: 1_000_000,
            timestamp: 1_700_000_000,
        };
        let live_no_meta = EngineTorrentStatus {
            hash: "09ee2ba69e61709ef60d9f014fa1e855eae17acf".to_string(),
            file_stats: Vec::new(),
            ..Default::default()
        };

        let online = merge_status(Some(&live_no_meta), Some(&kept));
        assert!(online.file_stats.is_empty());

        let offline = merge_status(None, Some(&kept));
        assert_eq!(offline.file_stats.len(), 1);
    }
}

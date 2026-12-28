use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, OptionalExtension};

use crate::types::PeerEndpoint;

use super::{BitlumenDb, DbError};

const MAX_INFO_CACHE_BLOB_BYTES: usize = 4 * 1024 * 1024;
const MAX_INFO_CACHE_ROWS: i64 = 256;

impl BitlumenDb {
    pub(crate) fn save_info_cache(&self, hash: &str, blob: &[u8]) -> Result<(), DbError> {
        self.save_info_cache_with_stats(hash, blob, None)
    }

    pub(crate) fn save_info_cache_with_stats(
        &self,
        hash: &str,
        blob: &[u8],
        file_stats_json: Option<&str>,
    ) -> Result<(), DbError> {
        let clean = hash.trim().to_ascii_lowercase();
        if clean.is_empty() || blob.is_empty() || blob.len() > MAX_INFO_CACHE_BLOB_BYTES {
            return Ok(());
        }
        let now_sec = now_unix_sec();
        let guard = self.lock_conn()?;
        guard.execute(
            "INSERT INTO info_cache (hash, torrent_blob, file_stats_json, updated_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(hash) DO UPDATE SET
               torrent_blob = excluded.torrent_blob,
               file_stats_json = COALESCE(excluded.file_stats_json, info_cache.file_stats_json),
               updated_at = excluded.updated_at",
            params![clean, blob, file_stats_json, now_sec],
        )?;
        guard.execute(
            "DELETE FROM info_cache WHERE hash NOT IN (
                SELECT hash FROM info_cache ORDER BY updated_at DESC LIMIT ?1
             )",
            params![MAX_INFO_CACHE_ROWS],
        )?;
        Ok(())
    }

    pub(crate) fn load_info_cache_stats(&self, hash: &str) -> Result<Option<String>, DbError> {
        let clean = hash.trim().to_ascii_lowercase();
        if clean.is_empty() {
            return Ok(None);
        }
        let guard = self.lock_conn()?;
        let raw: Option<Option<String>> = guard
            .query_row(
                "SELECT file_stats_json FROM info_cache WHERE hash = ?1",
                params![clean],
                |r| r.get(0),
            )
            .optional()?;
        Ok(raw.flatten().filter(|s| !s.is_empty()))
    }

    pub(crate) fn load_info_cache(&self, hash: &str) -> Result<Option<Vec<u8>>, DbError> {
        let clean = hash.trim().to_ascii_lowercase();
        if clean.is_empty() {
            return Ok(None);
        }
        let guard = self.lock_conn()?;
        let raw: Option<Vec<u8>> = guard
            .query_row(
                "SELECT torrent_blob FROM info_cache WHERE hash = ?1",
                params![clean],
                |r| r.get(0),
            )
            .optional()?;
        Ok(raw.filter(|b| !b.is_empty()))
    }

    pub(crate) fn get_probe_json(&self, cache_key: &str) -> Result<Option<String>, DbError> {
        let guard = self.lock_conn()?;
        guard
            .query_row(
                "SELECT probe_json FROM probes WHERE cache_key = ?1",
                params![cache_key],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    pub(crate) fn put_probe_json(&self, cache_key: &str, probe_json: &str) -> Result<(), DbError> {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let guard = self.lock_conn()?;
        guard.execute(
            "INSERT INTO probes (cache_key, probe_json, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(cache_key) DO UPDATE SET probe_json = excluded.probe_json, updated_at = excluded.updated_at",
            params![cache_key, probe_json, now_ms],
        )?;
        guard.execute(
            "DELETE FROM probes WHERE cache_key NOT IN (
                SELECT cache_key FROM probes ORDER BY updated_at DESC LIMIT 500
             )",
            [],
        )?;
        Ok(())
    }

    pub(crate) fn save_peers(&self, hash: &str, peers: &[PeerEndpoint]) -> Result<(), DbError> {
        if peers.is_empty() {
            return Ok(());
        }
        let now_sec = now_unix_sec();
        let guard = self.lock_conn()?;
        for peer in peers.iter().take(64) {
            if peer.ip.trim().is_empty() || peer.port == 0 {
                continue;
            }
            let addr = peer.format_addr();
            guard.execute(
                "INSERT INTO peer_cache (hash, addr, seen_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(hash, addr) DO UPDATE SET seen_at = excluded.seen_at",
                params![hash, addr, now_sec],
            )?;
        }
        guard.execute(
            "DELETE FROM peer_cache WHERE hash = ?1 AND addr NOT IN (
                SELECT addr FROM peer_cache WHERE hash = ?1 ORDER BY seen_at DESC LIMIT 64
             )",
            params![hash],
        )?;
        let stale_before = now_sec.saturating_sub(86_400);
        guard.execute(
            "DELETE FROM peer_cache WHERE seen_at < ?1",
            params![stale_before],
        )?;
        Ok(())
    }

    pub(crate) fn load_fresh_peers(
        &self,
        hash: &str,
        max_age_sec: i64,
        limit: usize,
    ) -> Result<Vec<PeerEndpoint>, DbError> {
        let cutoff = now_unix_sec().saturating_sub(max_age_sec.max(0));
        let lim = i64::try_from(limit.max(1)).unwrap_or(64);
        let guard = self.lock_conn()?;
        let mut stmt = guard.prepare(
            "SELECT addr FROM peer_cache WHERE hash = ?1 AND seen_at >= ?2 ORDER BY seen_at DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![hash, cutoff, lim], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            if let Some(ep) = PeerEndpoint::parse_addr(&r?) {
                out.push(ep);
            }
        }
        Ok(out)
    }

    pub(crate) fn save_keyframe_plan(&self, key: &str, plan_json: &str) -> Result<(), DbError> {
        let now_sec = now_unix_sec();
        let guard = self.lock_conn()?;
        guard.execute(
            "INSERT INTO keyframe_plans (cache_key, plan_json, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(cache_key) DO UPDATE SET plan_json = excluded.plan_json, updated_at = excluded.updated_at",
            params![key, plan_json, now_sec],
        )?;
        guard.execute(
            "DELETE FROM keyframe_plans WHERE cache_key NOT IN (
                SELECT cache_key FROM keyframe_plans ORDER BY updated_at DESC LIMIT 256
             )",
            [],
        )?;
        Ok(())
    }

    pub(crate) fn load_keyframe_plan(&self, key: &str) -> Result<Option<String>, DbError> {
        let guard = self.lock_conn()?;
        guard
            .query_row(
                "SELECT plan_json FROM keyframe_plans WHERE cache_key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
    }
}

fn now_unix_sec() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

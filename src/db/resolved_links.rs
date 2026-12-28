#![forbid(unsafe_code)]

use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, OptionalExtension};

use super::{BitlumenDb, DbError};

pub(crate) const MAX_RESOLVED_LINKS_ROWS: i64 = 1024;
pub(crate) const RESOLVED_LINKS_TTL_SEC: i64 = 24 * 3600;
const MAX_INFO_CACHE_ROWS: i64 = 256;
const MAX_PROBES_ROWS: i64 = 500;
const MAX_KEYFRAME_PLANS_ROWS: i64 = 500;
const MAX_PEER_CACHE_ROWS: i64 = 2000;
const PEER_CACHE_TTL_SEC: i64 = 7 * 24 * 3600;
const DEVICE_CODE_GRACE_MS: i64 = 60_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedLinkRow {
    pub(crate) source_id: String,
    pub(crate) hash: String,
    pub(crate) file_spec: String,
    pub(crate) link: String,
    pub(crate) title: String,
    pub(crate) size_bytes: i64,
    pub(crate) quality: Option<i64>,
    pub(crate) seeders: i64,
    pub(crate) peers: i64,
    pub(crate) tracker: Option<String>,
    pub(crate) voices_json: Option<String>,
    pub(crate) dynamic_range: Option<String>,
    pub(crate) updated_at: i64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GcReport {
    pub(crate) resolved_links: usize,
    pub(crate) info_cache: usize,
    pub(crate) probes: usize,
    pub(crate) keyframe_plans: usize,
    pub(crate) peer_cache: usize,
    pub(crate) expired_device_codes: usize,
}

fn now_unix_sec() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl BitlumenDb {
    pub(crate) fn upsert_resolved_links(&self, rows: &[ResolvedLinkRow]) -> Result<(), DbError> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut guard = self.lock_conn()?;
        let tx = guard.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO resolved_links (
                    source_id, hash, file_spec, link, title, size_bytes, quality,
                    seeders, peers, tracker, voices_json, dynamic_range, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                 ON CONFLICT(source_id) DO UPDATE SET
                    hash = excluded.hash,
                    file_spec = excluded.file_spec,
                    link = excluded.link,
                    title = excluded.title,
                    size_bytes = excluded.size_bytes,
                    quality = excluded.quality,
                    seeders = excluded.seeders,
                    peers = excluded.peers,
                    tracker = excluded.tracker,
                    voices_json = excluded.voices_json,
                    dynamic_range = excluded.dynamic_range,
                    updated_at = excluded.updated_at",
            )?;
            for r in rows {
                stmt.execute(params![
                    r.source_id,
                    r.hash,
                    r.file_spec,
                    r.link,
                    r.title,
                    r.size_bytes,
                    r.quality,
                    r.seeders,
                    r.peers,
                    r.tracker,
                    r.voices_json,
                    r.dynamic_range,
                    r.updated_at,
                ])?;
            }
        }
        tx.execute(
            "DELETE FROM resolved_links WHERE source_id NOT IN (
                SELECT source_id FROM resolved_links ORDER BY updated_at DESC LIMIT ?1
             )",
            params![MAX_RESOLVED_LINKS_ROWS],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn get_resolved_link(
        &self,
        source_id: &str,
    ) -> Result<Option<ResolvedLinkRow>, DbError> {
        let cutoff = now_unix_sec().saturating_sub(RESOLVED_LINKS_TTL_SEC);
        let guard = self.lock_conn()?;
        guard
            .query_row(
                "SELECT source_id, hash, file_spec, link, title, size_bytes, quality,
                        seeders, peers, tracker, voices_json, dynamic_range, updated_at
                 FROM resolved_links
                 WHERE source_id = ?1 AND updated_at >= ?2",
                params![source_id, cutoff],
                |r| {
                    Ok(ResolvedLinkRow {
                        source_id: r.get(0)?,
                        hash: r.get(1)?,
                        file_spec: r.get(2)?,
                        link: r.get(3)?,
                        title: r.get(4)?,
                        size_bytes: r.get(5)?,
                        quality: r.get(6)?,
                        seeders: r.get(7)?,
                        peers: r.get(8)?,
                        tracker: r.get(9)?,
                        voices_json: r.get(10)?,
                        dynamic_range: r.get(11)?,
                        updated_at: r.get(12)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub(crate) fn run_periodic_gc(&self, now_sec: i64, now_ms: i64) -> Result<GcReport, DbError> {
        let mut guard = self.lock_conn()?;
        let tx = guard.transaction()?;
        let links_cutoff = now_sec.saturating_sub(RESOLVED_LINKS_TTL_SEC);
        let resolved_links = tx.execute(
            "DELETE FROM resolved_links WHERE updated_at < ?1 OR source_id NOT IN (
                SELECT source_id FROM resolved_links ORDER BY updated_at DESC LIMIT ?2
             )",
            params![links_cutoff, MAX_RESOLVED_LINKS_ROWS],
        )?;
        let info_cache = tx.execute(
            "DELETE FROM info_cache WHERE hash NOT IN (
                SELECT hash FROM info_cache ORDER BY updated_at DESC LIMIT ?1
             )",
            params![MAX_INFO_CACHE_ROWS],
        )?;
        let probes = tx.execute(
            "DELETE FROM probes WHERE cache_key NOT IN (
                SELECT cache_key FROM probes ORDER BY updated_at DESC LIMIT ?1
             )",
            params![MAX_PROBES_ROWS],
        )?;
        let keyframe_plans = tx.execute(
            "DELETE FROM keyframe_plans WHERE cache_key NOT IN (
                SELECT cache_key FROM keyframe_plans ORDER BY updated_at DESC LIMIT ?1
             )",
            params![MAX_KEYFRAME_PLANS_ROWS],
        )?;
        let peer_cutoff = now_sec.saturating_sub(PEER_CACHE_TTL_SEC);
        let peer_cache = tx.execute(
            "DELETE FROM peer_cache WHERE seen_at < ?1 OR rowid NOT IN (
                SELECT rowid FROM peer_cache ORDER BY seen_at DESC LIMIT ?2
             )",
            params![peer_cutoff, MAX_PEER_CACHE_ROWS],
        )?;
        let code_cutoff = now_ms.saturating_sub(DEVICE_CODE_GRACE_MS);
        let expired_device_codes = tx.execute(
            "DELETE FROM v1_device_codes WHERE expires_at < ?1",
            params![code_cutoff],
        )?;
        tx.commit()?;
        Ok(GcReport {
            resolved_links,
            info_cache,
            probes,
            keyframe_plans,
            peer_cache,
            expired_device_codes,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn temp_db(tag: &str) -> (BitlumenDb, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "bl-db-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = BitlumenDb::open(&dir.join("db.sqlite")).unwrap();
        (db, dir)
    }

    #[test]
    fn resolved_links_upsert_ttl_and_gc() {
        let (db, dir) = temp_db("gc");
        let now = now_unix_sec();
        let fresh = ResolvedLinkRow {
            source_id: "h1:s0e0".to_string(),
            hash: "h1".to_string(),
            file_spec: "s0e0".to_string(),
            link: "magnet:?xt=urn:btih:h1".to_string(),
            title: "Fresh".to_string(),
            size_bytes: 100,
            quality: Some(1080),
            seeders: 10,
            peers: 15,
            tracker: Some("tr".to_string()),
            voices_json: None,
            dynamic_range: None,
            updated_at: now,
        };
        let stale = ResolvedLinkRow {
            source_id: "h2:s0e0".to_string(),
            hash: "h2".to_string(),
            updated_at: now - RESOLVED_LINKS_TTL_SEC - 10,
            ..fresh.clone()
        };
        db.upsert_resolved_links(&[fresh.clone(), stale]).unwrap();
        assert_eq!(db.get_resolved_link("h1:s0e0").unwrap().unwrap(), fresh);
        assert!(db.get_resolved_link("h2:s0e0").unwrap().is_none());

        db.save_info_cache_with_stats("h1", b"torrent", Some("[{\"id\":1}]"))
            .unwrap();
        assert_eq!(
            db.load_info_cache_stats("h1").unwrap().as_deref(),
            Some("[{\"id\":1}]")
        );

        let report = db.run_periodic_gc(now, now * 1000).unwrap();
        assert_eq!(report.resolved_links, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

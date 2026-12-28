use rusqlite::{params, OptionalExtension, Row};

use crate::types::TorrentFileStat;

use super::{BitlumenDb, DbError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeptTorrent {
    pub(crate) hash: String,
    pub(crate) title: String,
    pub(crate) name: String,
    pub(crate) link: String,
    pub(crate) poster: String,
    pub(crate) category: String,
    pub(crate) data: String,
    pub(crate) torrent_bytes: Option<Vec<u8>>,
    pub(crate) file_stats: Vec<TorrentFileStat>,
    pub(crate) torrent_size: i64,
    pub(crate) timestamp: i64,
}

impl BitlumenDb {
    pub(crate) fn get_torrent(&self, hash: &str) -> Result<Option<KeptTorrent>, DbError> {
        let clean = hash.trim().to_ascii_lowercase();
        let guard = self.lock_conn()?;
        guard
            .query_row(
                "SELECT hash, title, name, link, poster, category, data, file_stats_json, torrent_size, timestamp
                 FROM torrents WHERE hash = ?1",
                params![clean],
                row_to_kept_torrent,
            )
            .optional()
            .map_err(Into::into)
    }

    pub(crate) fn get_torrent_blob(&self, hash: &str) -> Result<Option<Vec<u8>>, DbError> {
        let clean = hash.trim().to_ascii_lowercase();
        let guard = self.lock_conn()?;
        let raw: Option<Option<Vec<u8>>> = guard
            .query_row(
                "SELECT torrent_blob FROM torrents WHERE hash = ?1",
                params![clean],
                |r| r.get(0),
            )
            .optional()?;
        Ok(raw.flatten().filter(|b| !b.is_empty()))
    }

    pub(crate) fn list_torrents(&self) -> Result<Vec<KeptTorrent>, DbError> {
        let guard = self.lock_conn()?;
        let mut stmt = guard.prepare(
            "SELECT hash, title, name, link, poster, category, data, file_stats_json, torrent_size, timestamp
             FROM torrents ORDER BY timestamp DESC, title DESC",
        )?;
        let rows = stmt.query_map([], row_to_kept_torrent)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub(crate) fn upsert_torrent(&self, entry: &KeptTorrent) -> Result<(), DbError> {
        let hash = entry.hash.trim().to_ascii_lowercase();
        let file_stats_json =
            serde_json::to_string(&entry.file_stats).unwrap_or_else(|_| "[]".to_string());
        let guard = self.lock_conn()?;
        guard.execute(
            "INSERT INTO torrents (
                hash, title, name, link, poster, category, data, torrent_blob, file_stats_json, torrent_size, timestamp
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(hash) DO UPDATE SET
                title = excluded.title,
                name = CASE WHEN excluded.name != '' THEN excluded.name ELSE torrents.name END,
                link = CASE WHEN excluded.link != '' THEN excluded.link ELSE torrents.link END,
                poster = excluded.poster,
                category = excluded.category,
                data = excluded.data,
                torrent_blob = COALESCE(excluded.torrent_blob, torrents.torrent_blob),
                file_stats_json = CASE WHEN excluded.file_stats_json != '[]' THEN excluded.file_stats_json ELSE torrents.file_stats_json END,
                torrent_size = CASE WHEN excluded.torrent_size > 0 THEN excluded.torrent_size ELSE torrents.torrent_size END,
                timestamp = excluded.timestamp",
            params![
                hash,
                entry.title,
                entry.name,
                entry.link,
                entry.poster,
                entry.category,
                entry.data,
                entry.torrent_bytes.as_deref(),
                file_stats_json,
                entry.torrent_size,
                entry.timestamp,
            ],
        )?;
        Ok(())
    }

    pub(crate) fn save_torrent_blob(&self, hash: &str, blob: &[u8]) -> Result<bool, DbError> {
        if blob.is_empty() {
            return Ok(false);
        }
        let guard = self.lock_conn()?;
        let changed = guard.execute(
            "UPDATE torrents SET torrent_blob = ?1 WHERE hash = ?2 AND torrent_blob IS NULL",
            params![blob, hash],
        )?;
        Ok(changed > 0)
    }

    pub(crate) fn has_missing_torrent_blob(&self, hash: &str) -> bool {
        let Ok(guard) = self.lock_conn() else {
            return false;
        };
        guard
            .query_row(
                "SELECT 1 FROM torrents WHERE hash = ?1 AND torrent_blob IS NULL",
                params![hash],
                |_| Ok(()),
            )
            .is_ok()
    }
}

fn row_to_kept_torrent(row: &Row<'_>) -> rusqlite::Result<KeptTorrent> {
    let stats_json: String = row.get(7)?;
    let file_stats = serde_json::from_str::<Vec<TorrentFileStat>>(&stats_json).unwrap_or_default();
    Ok(KeptTorrent {
        hash: row.get(0)?,
        title: row.get(1)?,
        name: row.get(2)?,
        link: row.get(3)?,
        poster: row.get(4)?,
        category: row.get(5)?,
        data: row.get(6)?,
        torrent_bytes: None,
        file_stats,
        torrent_size: row.get(8)?,
        timestamp: row.get(9)?,
    })
}

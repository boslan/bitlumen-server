#![forbid(unsafe_code)]

pub(crate) mod caches;
pub(crate) mod resolved_links;
pub(crate) mod settings;
pub(crate) mod torrents;
pub(crate) mod v1;

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use rusqlite::{params, Connection, OptionalExtension};

pub(crate) use settings::{BitlumenSettings, CustomSearchSource};
pub(crate) use torrents::KeptTorrent;

const CURRENT_SCHEMA_VERSION: i64 = 2;

const SCHEMA_SQL: &str = r#"
  PRAGMA journal_mode = WAL;
  PRAGMA synchronous = NORMAL;
  PRAGMA busy_timeout = 5000;

  CREATE TABLE IF NOT EXISTS torrents (
    hash TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    name TEXT NOT NULL,
    link TEXT NOT NULL,
    poster TEXT NOT NULL,
    category TEXT NOT NULL,
    data TEXT NOT NULL,
    torrent_blob BLOB,
    file_stats_json TEXT NOT NULL,
    torrent_size INTEGER NOT NULL,
    timestamp INTEGER NOT NULL
  );

  CREATE TABLE IF NOT EXISTS viewed (
    hash TEXT NOT NULL,
    file_index INTEGER NOT NULL,
    PRIMARY KEY (hash, file_index)
  );

  CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY,
    value_json TEXT NOT NULL
  );

  CREATE TABLE IF NOT EXISTS probes (
    cache_key TEXT PRIMARY KEY,
    probe_json TEXT NOT NULL,
    updated_at INTEGER NOT NULL
  );

  CREATE TABLE IF NOT EXISTS kv (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
  );

  CREATE TABLE IF NOT EXISTS peer_cache (
    hash TEXT NOT NULL,
    addr TEXT NOT NULL,
    seen_at INTEGER NOT NULL,
    PRIMARY KEY (hash, addr)
  );

  CREATE TABLE IF NOT EXISTS keyframe_plans (
    cache_key TEXT PRIMARY KEY,
    plan_json TEXT NOT NULL,
    updated_at INTEGER NOT NULL
  );

  CREATE TABLE IF NOT EXISTS info_cache (
    hash TEXT PRIMARY KEY,
    torrent_blob BLOB NOT NULL,
    file_stats_json TEXT,
    updated_at INTEGER NOT NULL
  );

  CREATE TABLE IF NOT EXISTS resolved_links (
    source_id TEXT PRIMARY KEY,
    hash TEXT NOT NULL,
    file_spec TEXT NOT NULL,
    link TEXT NOT NULL,
    title TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    quality INTEGER,
    seeders INTEGER NOT NULL DEFAULT 0,
    peers INTEGER NOT NULL DEFAULT 0,
    tracker TEXT,
    voices_json TEXT,
    dynamic_range TEXT,
    updated_at INTEGER NOT NULL
  );

  CREATE TABLE IF NOT EXISTS v1_devices (
    id TEXT PRIMARY KEY,
    token_hash TEXT UNIQUE NOT NULL,
    label TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    revoked_at INTEGER,
    device_key_hash TEXT,
    sync_token_id TEXT,
    kind TEXT,
    platform TEXT,
    last_seen_at INTEGER,
    last_ip TEXT
  );

  CREATE TABLE IF NOT EXISTS v1_device_codes (
    device_code TEXT PRIMARY KEY,
    user_code TEXT UNIQUE NOT NULL,
    label TEXT NOT NULL,
    status TEXT NOT NULL,
    device_id TEXT,
    issued_token TEXT,
    issued_sync_token TEXT,
    device_key_hash TEXT,
    kind TEXT,
    platform TEXT,
    client_ip TEXT,
    expires_at INTEGER NOT NULL,
    created_at INTEGER NOT NULL
  );

  CREATE TABLE IF NOT EXISTS v1_sync_tokens (
    id TEXT PRIMARY KEY,
    token_hash TEXT UNIQUE NOT NULL,
    parent_device_id TEXT NOT NULL,
    name TEXT,
    created_at INTEGER NOT NULL,
    revoked_at INTEGER
  );

  CREATE INDEX IF NOT EXISTS idx_torrents_timestamp ON torrents(timestamp DESC);
  CREATE INDEX IF NOT EXISTS idx_peer_cache_seen_at ON peer_cache(hash, seen_at DESC);
  CREATE INDEX IF NOT EXISTS idx_v1_codes_expires ON v1_device_codes(expires_at);
  CREATE INDEX IF NOT EXISTS idx_v1_sync_parent ON v1_sync_tokens(parent_device_id);
  CREATE INDEX IF NOT EXISTS idx_v1_devices_sync ON v1_devices(sync_token_id);
  CREATE INDEX IF NOT EXISTS idx_resolved_links_updated ON resolved_links(updated_at);
"#;

#[derive(Debug)]
pub(crate) struct DbError(pub(crate) String);

impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DbError {}

impl From<rusqlite::Error> for DbError {
    fn from(err: rusqlite::Error) -> Self {
        Self(err.to_string())
    }
}

fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, DbError> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn migrate_schema(conn: &Connection) -> Result<(), DbError> {
    conn.execute_batch(SCHEMA_SQL)?;
    for (table, column, col_type) in [
        ("v1_devices", "device_key_hash", "TEXT"),
        ("v1_devices", "sync_token_id", "TEXT"),
        ("v1_devices", "kind", "TEXT"),
        ("v1_devices", "platform", "TEXT"),
        ("v1_devices", "last_seen_at", "INTEGER"),
        ("v1_devices", "last_ip", "TEXT"),
        ("v1_device_codes", "issued_sync_token", "TEXT"),
        ("v1_device_codes", "device_key_hash", "TEXT"),
        ("v1_device_codes", "kind", "TEXT"),
        ("v1_device_codes", "platform", "TEXT"),
        ("v1_device_codes", "client_ip", "TEXT"),
        ("v1_sync_tokens", "name", "TEXT"),
        ("info_cache", "file_stats_json", "TEXT"),
    ] {
        if !has_column(conn, table, column)? {
            conn.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN {column} {col_type};"
            ))?;
        }
    }
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version < CURRENT_SCHEMA_VERSION {
        conn.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)?;
    }
    Ok(())
}

#[derive(Clone)]
pub(crate) struct BitlumenDb {
    conn: Arc<Mutex<Connection>>,
    pub(super) settings_cache: Arc<RwLock<Arc<BitlumenSettings>>>,
    pub(super) last_data_version: Arc<std::sync::atomic::AtomicI64>,
}

impl BitlumenDb {
    pub(crate) fn open(path: &Path) -> Result<Self, DbError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| DbError(format!("create db dir: {e}")))?;
            }
        }
        let conn = Connection::open(path)?;
        migrate_schema(&conn)?;
        let initial_settings = settings::read_settings_from_conn(&conn)?;
        let initial_version: i64 = conn.query_row("PRAGMA data_version", [], |r| r.get(0))?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            settings_cache: Arc::new(RwLock::new(Arc::new(initial_settings))),
            last_data_version: Arc::new(std::sync::atomic::AtomicI64::new(initial_version)),
        })
    }

    #[cfg(test)]
    pub(crate) fn open_in_memory() -> Result<Self, DbError> {
        let conn = Connection::open_in_memory()?;
        migrate_schema(&conn)?;
        let initial_settings = settings::read_settings_from_conn(&conn)?;
        let initial_version: i64 = conn.query_row("PRAGMA data_version", [], |r| r.get(0))?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            settings_cache: Arc::new(RwLock::new(Arc::new(initial_settings))),
            last_data_version: Arc::new(std::sync::atomic::AtomicI64::new(initial_version)),
        })
    }

    pub(crate) fn lock_conn(&self) -> Result<MutexGuard<'_, Connection>, DbError> {
        self.conn
            .lock()
            .map_err(|_| DbError("db lock poisoned".into()))
    }

    pub(crate) fn cached_settings(&self) -> Arc<BitlumenSettings> {
        self.settings_cache
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    pub(crate) async fn run_blocking<T, F>(&self, f: F) -> Result<T, DbError>
    where
        T: Send + 'static,
        F: FnOnce(&BitlumenDb) -> Result<T, DbError> + Send + 'static,
    {
        let db = self.clone();
        tokio::task::spawn_blocking(move || f(&db))
            .await
            .map_err(|e| DbError(format!("db task join error: {e}")))?
    }

    #[cfg(test)]
    pub(crate) fn journal_mode(&self) -> Result<String, DbError> {
        let guard = self.lock_conn()?;
        let mode: String = guard.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        Ok(mode)
    }

    #[cfg(test)]
    pub(crate) fn user_version(&self) -> Result<i64, DbError> {
        let guard = self.lock_conn()?;
        let version: i64 = guard.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        Ok(version)
    }

    pub(crate) fn get_kv(&self, key: &str) -> Result<Option<String>, DbError> {
        let guard = self.lock_conn()?;
        guard
            .query_row("SELECT value FROM kv WHERE key = ?1", params![key], |r| {
                r.get(0)
            })
            .optional()
            .map_err(Into::into)
    }

    pub(crate) fn set_kv(&self, key: &str, value: &str) -> Result<(), DbError> {
        let guard = self.lock_conn()?;
        guard.execute(
            "INSERT INTO kv (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;
    use crate::types::{PeerEndpoint, TorrentFileStat};
    use std::sync::Barrier;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn wal_schema_crud_and_settings_merge() {
        let dir = std::env::temp_dir().join(format!(
            "bitlumen-db-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db_path = dir.join("bitlumen.sqlite");
        let db = BitlumenDb::open(&db_path).unwrap();
        assert_eq!(db.journal_mode().unwrap().to_ascii_lowercase(), "wal");
        assert_eq!(db.user_version().unwrap(), CURRENT_SCHEMA_VERSION);

        let entry = KeptTorrent {
            hash: "ABCDEF0123456789ABCDEF0123456789ABCDEF01".to_string(),
            title: "Movie Title".to_string(),
            name: "movie.mkv".to_string(),
            link: "magnet:?xt=urn:btih:abcdef0123456789abcdef0123456789abcdef01".to_string(),
            poster: String::new(),
            category: "movie".to_string(),
            data: "{}".to_string(),
            torrent_bytes: Some(vec![1, 2, 3]),
            file_stats: vec![TorrentFileStat {
                id: 1,
                path: "movie.mkv".to_string(),
                length: 1024,
            }],
            torrent_size: 1024,
            timestamp: 1700000000,
        };
        db.upsert_torrent(&entry).unwrap();
        let fetched = db
            .get_torrent("abcdef0123456789abcdef0123456789abcdef01")
            .unwrap()
            .unwrap();
        assert_eq!(fetched.title, "Movie Title");
        assert!(fetched.torrent_bytes.is_none());
        assert_eq!(
            db.get_torrent_blob("abcdef0123456789abcdef0123456789abcdef01")
                .unwrap()
                .as_deref(),
            Some(&[1u8, 2, 3][..])
        );

        let updated = db
            .patch_settings(
                &serde_json::json!({ "FriendlyName": "LivingRoom", "ConnectionsLimit": 75 }),
            )
            .unwrap();
        assert_eq!(updated.friendly_name, "LivingRoom");
        assert_eq!(updated.connections_limit, 75);
        assert_eq!(updated.retrackers_mode, 1);

        db.put_probe_json("k1", "{\"ok\":true}").unwrap();
        assert_eq!(
            db.get_probe_json("k1").unwrap().as_deref(),
            Some("{\"ok\":true}")
        );

        db.set_kv("acme_state", "ready").unwrap();
        assert_eq!(db.get_kv("acme_state").unwrap().as_deref(), Some("ready"));

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_patch_settings_preserves_disjoint_fields() {
        let dir = std::env::temp_dir().join(format!(
            "bitlumen-concurrent-patch-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = Arc::new(BitlumenDb::open(&dir.join("bitlumen.sqlite")).unwrap());
        let db_a = Arc::clone(&db);
        let db_b = Arc::clone(&db);
        let barrier = Arc::new(Barrier::new(2));
        let bar_a = Arc::clone(&barrier);
        let bar_b = Arc::clone(&barrier);

        let t1 = std::thread::spawn(move || {
            bar_a.wait();
            db_a.patch_settings(&serde_json::json!({ "FriendlyName": "Den" }))
                .unwrap();
        });
        let t2 = std::thread::spawn(move || {
            bar_b.wait();
            db_b.patch_settings(&serde_json::json!({ "ConnectionsLimit": 99 }))
                .unwrap();
        });
        t1.join().unwrap();
        t2.join().unwrap();

        let final_settings = db.get_settings().unwrap();
        assert_eq!(final_settings.friendly_name, "Den");
        assert_eq!(final_settings.connections_limit, 99);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn peer_cache_blob_backfill_and_keyframe_plans_roundtrip() {
        let db = BitlumenDb::open_in_memory().unwrap();
        assert_eq!(db.user_version().unwrap(), CURRENT_SCHEMA_VERSION);
        let hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        db.upsert_torrent(&KeptTorrent {
            hash: hash.to_string(),
            title: "Sample".to_string(),
            name: "Sample".to_string(),
            link: format!("magnet:?xt=urn:btih:{hash}"),
            poster: String::new(),
            category: String::new(),
            data: String::new(),
            torrent_bytes: None,
            file_stats: vec![],
            torrent_size: 100,
            timestamp: 1,
        })
        .unwrap();
        assert!(db.has_missing_torrent_blob(hash));
        assert!(db.save_torrent_blob(hash, b"d4:info0:e").unwrap());
        assert!(!db.has_missing_torrent_blob(hash));
        assert!(!db.save_torrent_blob(hash, b"other").unwrap());
        assert_eq!(
            db.get_torrent_blob(hash).unwrap().as_deref(),
            Some(b"d4:info0:e".as_slice())
        );

        let peers: Vec<PeerEndpoint> = (0..70)
            .map(|i| PeerEndpoint {
                ip: format!("1.2.3.{}", i + 1),
                port: 6881 + i,
            })
            .collect();
        db.save_peers(hash, &peers).unwrap();
        let loaded = db.load_fresh_peers(hash, 86_400, 64).unwrap();
        assert_eq!(loaded.len(), 64);

        db.save_keyframe_plan("k:1", "{\"indexed\":true}").unwrap();
        assert_eq!(
            db.load_keyframe_plan("k:1").unwrap().as_deref(),
            Some("{\"indexed\":true}")
        );

        db.save_info_cache(hash, b"d4:info4:teste").unwrap();
        assert_eq!(
            db.load_info_cache(hash).unwrap().as_deref(),
            Some(b"d4:info4:teste".as_slice())
        );
        // Oversized or empty blobs are ignored cleanly.
        db.save_info_cache(hash, &[]).unwrap();
        assert_eq!(
            db.load_info_cache(hash).unwrap().as_deref(),
            Some(b"d4:info4:teste".as_slice())
        );

        // Corrupt settings JSON must fail closed rather than silently resetting auth settings.
        {
            let guard = db.conn.lock().unwrap();
            guard
                .execute(
                    "INSERT INTO settings (key, value_json) VALUES ('main', '{not-json')
                     ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
                    [],
                )
                .unwrap();
        }
        assert!(db.get_settings().is_err());
    }
}

use std::sync::Arc;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::{BitlumenDb, DbError};

pub(crate) type SettingsDelta = (Arc<BitlumenSettings>, Arc<BitlumenSettings>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CustomSearchSource {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) url: String,
    #[serde(rename = "apiKey", default)]
    pub(crate) api_key: Option<String>,
    #[serde(default = "default_true")]
    pub(crate) enabled: bool,
    #[serde(default = "default_owner")]
    pub(crate) origin: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct BitlumenSettings {
    #[serde(rename = "RetrackersMode")]
    pub(crate) retrackers_mode: i64,
    #[serde(rename = "TorrentDisconnectTimeout")]
    pub(crate) torrent_disconnect_timeout: i64,
    #[serde(rename = "FriendlyName")]
    pub(crate) friendly_name: String,
    #[serde(rename = "DownloadRateLimit")]
    pub(crate) download_rate_limit: i64,
    #[serde(rename = "UploadRateLimit")]
    pub(crate) upload_rate_limit: i64,
    #[serde(rename = "ConnectionsLimit")]
    pub(crate) connections_limit: i64,
    #[serde(rename = "authPassword")]
    pub(crate) auth_password: String,
    #[serde(rename = "authPasswordOverridden", default)]
    pub(crate) auth_password_overridden: bool,
    #[serde(rename = "authPasswordRev", default)]
    pub(crate) auth_password_rev: u64,
    #[serde(rename = "jackettUrl")]
    pub(crate) jackett_url: String,
    #[serde(rename = "jackettKey")]
    pub(crate) jackett_key: String,
    #[serde(rename = "prowlarrUrl")]
    pub(crate) prowlarr_url: String,
    #[serde(rename = "prowlarrKey")]
    pub(crate) prowlarr_key: String,
    #[serde(rename = "customSources")]
    pub(crate) custom_sources: Vec<CustomSearchSource>,
    #[serde(rename = "disabledSourceIds")]
    pub(crate) disabled_source_ids: Vec<String>,
    #[serde(rename = "networkMode")]
    pub(crate) network_mode: String,
    #[serde(rename = "coordinatorUrl")]
    pub(crate) coordinator_url: String,
    #[serde(rename = "directDomain")]
    pub(crate) direct_domain: String,
    #[serde(rename = "customUrl")]
    pub(crate) custom_url: String,
    #[serde(rename = "httpsVia")]
    pub(crate) https_via: String,
    #[serde(rename = "tlsCertFile")]
    pub(crate) tls_cert_file: String,
    #[serde(rename = "tlsKeyFile")]
    pub(crate) tls_key_file: String,
    #[serde(rename = "listenPort")]
    pub(crate) listen_port: u16,
}

impl Default for BitlumenSettings {
    fn default() -> Self {
        Self {
            retrackers_mode: 1,
            torrent_disconnect_timeout: 30,
            friendly_name: "bitlumen".to_string(),
            download_rate_limit: 0,
            upload_rate_limit: 625,
            connections_limit: 100,
            auth_password: String::new(),
            auth_password_overridden: false,
            auth_password_rev: 0,
            jackett_url: String::new(),
            jackett_key: String::new(),
            prowlarr_url: String::new(),
            prowlarr_key: String::new(),
            custom_sources: Vec::new(),
            disabled_source_ids: Vec::new(),
            network_mode: String::new(),
            coordinator_url: String::new(),
            direct_domain: String::new(),
            custom_url: String::new(),
            https_via: String::new(),
            tls_cert_file: String::new(),
            tls_key_file: String::new(),
            listen_port: 0,
        }
    }
}

impl BitlumenSettings {
    pub(crate) fn effective_password<'a>(&'a self, cfg_pass: Option<&'a str>) -> &'a str {
        if self.auth_password_overridden {
            return self.auth_password.trim();
        }
        cfg_pass
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.auth_password.trim())
    }
}

impl BitlumenDb {
    pub(crate) fn get_settings(&self) -> Result<BitlumenSettings, DbError> {
        let guard = self.lock_conn()?;
        read_settings_from_conn(&guard)
    }

    pub(crate) fn patch_settings(
        &self,
        patch: &serde_json::Value,
    ) -> Result<BitlumenSettings, DbError> {
        let guard = self.lock_conn()?;
        let current = read_settings_from_conn(&guard)?;
        let mut merged_val = serde_json::to_value(&current)
            .map_err(|e| DbError(format!("serialize settings: {e}")))?;
        if let (Some(base), Some(obj)) = (merged_val.as_object_mut(), patch.as_object()) {
            for (k, v) in obj {
                base.insert(k.clone(), v.clone());
            }
        }
        let next: BitlumenSettings = serde_json::from_value(merged_val)
            .map_err(|e| DbError(format!("invalid settings patch: {e}")))?;
        let serialized = serde_json::to_string(&next)
            .map_err(|e| DbError(format!("serialize settings: {e}")))?;
        guard.execute(
            "INSERT INTO settings (key, value_json) VALUES ('main', ?1)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
            params![serialized],
        )?;
        *self
            .settings_cache
            .write()
            .unwrap_or_else(|poison| poison.into_inner()) = Arc::new(next.clone());
        Ok(next)
    }

    /// Re-reads `settings` only when SQLite `PRAGMA data_version` changed (an external connection committed a write).
    /// Returns `Some((previous, updated))` when reloaded, or `None` when unchanged.
    pub(crate) fn sync_settings_from_disk_if_changed(
        &self,
    ) -> Result<Option<SettingsDelta>, DbError> {
        use std::sync::atomic::Ordering;

        let guard = self.lock_conn()?;
        let data_version: i64 = guard.query_row("PRAGMA data_version", [], |r| r.get(0))?;
        if data_version == self.last_data_version.load(Ordering::Acquire) {
            return Ok(None);
        }
        let next = Arc::new(read_settings_from_conn(&guard)?);
        let prev = {
            let mut cache = self
                .settings_cache
                .write()
                .unwrap_or_else(|poison| poison.into_inner());
            let old = cache.clone();
            *cache = next.clone();
            old
        };
        self.last_data_version
            .store(data_version, Ordering::Release);
        Ok(Some((prev, next)))
    }
}

pub(crate) fn read_settings_from_conn(conn: &Connection) -> Result<BitlumenSettings, DbError> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = 'main'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    match raw {
        Some(json) => {
            serde_json::from_str(&json).map_err(|e| DbError(format!("corrupt settings JSON: {e}")))
        }
        None => Ok(BitlumenSettings::default()),
    }
}

fn default_true() -> bool {
    true
}

fn default_owner() -> String {
    "owner".to_string()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn data_version_sync_reloads_external_password_changes_and_clears_sessions() {
        let dir = std::env::temp_dir().join(format!(
            "bl-sync-test-{}-{}",
            std::process::id(),
            crate::v1::now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("bitlumen.sqlite");

        let db = BitlumenDb::open(&db_path).unwrap();
        let sessions = crate::auth::OwnerSessions::new();
        let tok = sessions.create_session(crate::v1::now_ms());
        let mut h = axum::http::HeaderMap::new();
        h.insert(
            axum::http::header::COOKIE,
            axum::http::HeaderValue::from_str(&format!("bitlumen_session={tok}")).unwrap(),
        );
        assert!(sessions.verify_cookie(&h, crate::v1::now_ms()));

        // No external write yet -> None, session stays valid.
        assert!(db.sync_settings_from_disk_if_changed().unwrap().is_none());
        assert!(sessions.verify_cookie(&h, crate::v1::now_ms()));

        // External SQLite connection writes the same effective password with overridden=true.
        let ext = Connection::open(&db_path).unwrap();
        let mut s = read_settings_from_conn(&ext).unwrap();
        s.auth_password = "pw1".to_string();
        s.auth_password_overridden = true;
        ext.execute(
            "INSERT INTO settings (key, value_json) VALUES ('main', ?1)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
            params![serde_json::to_string(&s).unwrap()],
        )
        .unwrap();

        crate::ui::local_auth::sync_settings_and_sessions(&db, &sessions, Some("pw1")).await;
        assert!(db.cached_settings().auth_password_overridden);
        assert!(!sessions.verify_cookie(&h, crate::v1::now_ms()));

        // Re-setting the exact same password with overridden=true bumps auth_password_rev and clears sessions.
        let tok_same = sessions.create_session(crate::v1::now_ms());
        let mut h_same = axum::http::HeaderMap::new();
        h_same.insert(
            axum::http::header::COOKIE,
            axum::http::HeaderValue::from_str(&format!("bitlumen_session={tok_same}")).unwrap(),
        );
        assert!(sessions.verify_cookie(&h_same, crate::v1::now_ms()));
        s.auth_password_rev = s.auth_password_rev.saturating_add(1);
        ext.execute(
            "INSERT INTO settings (key, value_json) VALUES ('main', ?1)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
            params![serde_json::to_string(&s).unwrap()],
        )
        .unwrap();
        crate::ui::local_auth::sync_settings_and_sessions(&db, &sessions, Some("pw1")).await;
        assert!(!sessions.verify_cookie(&h_same, crate::v1::now_ms()));

        // Unrelated patch_settings after an external write detects the diff via prev_settings snapshot.
        let tok2 = sessions.create_session(crate::v1::now_ms());
        let mut h2 = axum::http::HeaderMap::new();
        h2.insert(
            axum::http::header::COOKIE,
            axum::http::HeaderValue::from_str(&format!("bitlumen_session={tok2}")).unwrap(),
        );
        assert!(sessions.verify_cookie(&h2, crate::v1::now_ms()));
        s.auth_password = "pw2".to_string();
        ext.execute(
            "INSERT INTO settings (key, value_json) VALUES ('main', ?1)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
            params![serde_json::to_string(&s).unwrap()],
        )
        .unwrap();
        let prev = db.cached_settings();
        let updated = db
            .patch_settings(&serde_json::json!({ "ConnectionsLimit": 80 }))
            .unwrap();
        assert_ne!(
            prev.effective_password(None),
            updated.effective_password(None)
        );
        sessions.clear_all();
        assert!(!sessions.verify_cookie(&h2, crate::v1::now_ms()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

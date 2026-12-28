#![forbid(unsafe_code)]

mod devices;

use std::net::IpAddr;

use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;

use super::{BitlumenDb, DbError};

const MAX_PENDING_CODES: usize = 64;

#[derive(Debug, Clone)]
pub(crate) struct V1DeviceCodeRow {
    pub(crate) status: String,
    pub(crate) expires_at: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct V1PendingCodeDto {
    pub(crate) user_code: String,
    pub(crate) label: String,
    pub(crate) kind: Option<String>,
    pub(crate) platform: Option<String>,
    pub(crate) last_ip: Option<String>,
    pub(crate) is_lan: Option<bool>,
    pub(crate) device_key_tag: Option<String>,
    pub(crate) expires_at: i64,
    pub(crate) created_at: i64,
}

#[derive(Debug, Clone)]
pub(crate) struct V1DeviceAuthRow {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) revoked_at: Option<i64>,
    pub(crate) last_seen_at: Option<i64>,
    pub(crate) last_ip: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct V1DeviceSummaryDto {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) kind: Option<String>,
    pub(crate) platform: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) last_seen_at: Option<i64>,
    pub(crate) last_ip: Option<String>,
    pub(crate) is_lan: Option<bool>,
    pub(crate) group_id: String,
    pub(crate) via: String,
    pub(crate) device_key_tag: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct V1DeviceGroupDto {
    pub(crate) id: String,
    pub(crate) name: Option<String>,
    pub(crate) parent_device_id: Option<String>,
    pub(crate) sync_active: bool,
    pub(crate) can_rename: bool,
    pub(crate) created_at: i64,
    pub(crate) last_seen_at: i64,
}

pub(crate) struct NewV1Code<'a> {
    pub(crate) device_code: &'a str,
    pub(crate) user_code: &'a str,
    pub(crate) label: &'a str,
    pub(crate) device_key_hash: Option<&'a str>,
    pub(crate) kind: Option<&'a str>,
    pub(crate) platform: Option<&'a str>,
    pub(crate) client_ip: Option<&'a str>,
    pub(crate) expires_at: i64,
    pub(crate) created_at: i64,
}

pub(crate) struct ApproveV1Code<'a> {
    pub(crate) user_code: &'a str,
    pub(crate) device_id: &'a str,
    pub(crate) token_hash: &'a str,
    pub(crate) raw_token: &'a str,
    pub(crate) sync_token_id: &'a str,
    pub(crate) sync_token_hash: &'a str,
    pub(crate) raw_sync_token: &'a str,
    pub(crate) group_name: Option<&'a str>,
    pub(crate) now_ms: i64,
}

pub(crate) struct ClaimV1Device<'a> {
    pub(crate) sync_token_hash: &'a str,
    pub(crate) device_id: &'a str,
    pub(crate) token_hash: &'a str,
    pub(crate) label: &'a str,
    pub(crate) device_key_hash: Option<&'a str>,
    pub(crate) kind: Option<&'a str>,
    pub(crate) platform: Option<&'a str>,
    pub(crate) client_ip: Option<&'a str>,
    pub(crate) now_ms: i64,
}

pub(super) fn device_key_tag(dkh: Option<&str>) -> Option<String> {
    dkh.map(|h| h.chars().take(4).collect::<String>())
        .filter(|s| !s.is_empty())
}

pub(super) fn is_lan_ip(raw: Option<&str>) -> Option<bool> {
    let ip: IpAddr = raw?.trim().parse().ok()?;
    Some(crate::net_guard::ip::is_local_client_ip(ip, None))
}

#[derive(Debug)]
pub(crate) enum InsertCodeError {
    DuplicateUserCode,
    Db(DbError),
}

impl From<DbError> for InsertCodeError {
    fn from(err: DbError) -> Self {
        Self::Db(err)
    }
}

impl From<rusqlite::Error> for InsertCodeError {
    fn from(err: rusqlite::Error) -> Self {
        if let rusqlite::Error::SqliteFailure(sqlite_err, _) = &err {
            if sqlite_err.code == rusqlite::ErrorCode::ConstraintViolation {
                return Self::DuplicateUserCode;
            }
        }
        Self::Db(DbError::from(err))
    }
}

impl BitlumenDb {
    pub(crate) fn ensure_v1_stream_secret(&self) -> Result<Vec<u8>, DbError> {
        if let Some(hex_val) = self.get_kv("v1_stream_secret")? {
            if let Ok(bytes) = hex::decode(hex_val.trim()) {
                if bytes.len() == 32 {
                    return Ok(bytes);
                }
            }
        }
        let mut raw = [0u8; 32];
        SystemRandom::new()
            .fill(&mut raw)
            .map_err(|_| DbError("system RNG failed generating v1_stream_secret".to_string()))?;
        let encoded = hex::encode(raw);
        self.set_kv("v1_stream_secret", &encoded)?;
        Ok(raw.to_vec())
    }

    pub(crate) fn purge_expired_v1_codes(&self, now_ms: i64) -> Result<(), DbError> {
        let guard = self.lock_conn()?;
        guard.execute(
            "DELETE FROM v1_device_codes WHERE expires_at <= ?1",
            params![now_ms],
        )?;
        Ok(())
    }

    pub(crate) fn insert_v1_device_code(
        &self,
        item: &NewV1Code<'_>,
    ) -> Result<(), InsertCodeError> {
        let guard = self.lock_conn()?;
        guard.execute(
            "DELETE FROM v1_device_codes WHERE expires_at <= ?1",
            params![item.created_at],
        )?;
        if let Some(dkh) = item.device_key_hash {
            // Keep at most one pending pairing code per device key to avoid double confirmations.
            guard.execute(
                "DELETE FROM v1_device_codes WHERE device_key_hash = ?1 AND status = 'pending'",
                params![dkh],
            )?;
        }
        guard.execute(
            "INSERT INTO v1_device_codes (
                device_code, user_code, label, device_key_hash, kind, platform, client_ip,
                status, device_id, issued_token, issued_sync_token, expires_at, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', NULL, NULL, NULL, ?8, ?9)",
            params![
                item.device_code,
                item.user_code,
                item.label,
                item.device_key_hash,
                item.kind,
                item.platform,
                item.client_ip,
                item.expires_at,
                item.created_at
            ],
        )?;
        guard.execute(
            "DELETE FROM v1_device_codes WHERE device_code NOT IN (
                SELECT device_code FROM v1_device_codes ORDER BY created_at DESC LIMIT ?1
             )",
            params![i64::try_from(MAX_PENDING_CODES).unwrap_or(64)],
        )?;
        Ok(())
    }

    pub(crate) fn find_v1_code_by_device_code(
        &self,
        device_code: &str,
    ) -> Result<Option<V1DeviceCodeRow>, DbError> {
        let guard = self.lock_conn()?;
        guard
            .query_row(
                "SELECT status, expires_at
                 FROM v1_device_codes WHERE device_code = ?1",
                params![device_code],
                |r| {
                    Ok(V1DeviceCodeRow {
                        status: r.get(0)?,
                        expires_at: r.get(1)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub(crate) fn approve_v1_device_code(&self, req: &ApproveV1Code<'_>) -> Result<bool, DbError> {
        struct PendingMeta {
            label: String,
            device_key_hash: Option<String>,
            kind: Option<String>,
            platform: Option<String>,
            client_ip: Option<String>,
        }
        let mut guard = self.lock_conn()?;
        let tx = guard.transaction()?;
        let row: Option<PendingMeta> = tx
            .query_row(
                "SELECT label, device_key_hash, kind, platform, client_ip FROM v1_device_codes
                 WHERE user_code = ?1 AND status = 'pending' AND expires_at > ?2",
                params![req.user_code, req.now_ms],
                |r| {
                    Ok(PendingMeta {
                        label: r.get(0)?,
                        device_key_hash: r.get(1)?,
                        kind: r.get(2)?,
                        platform: r.get(3)?,
                        client_ip: r.get(4)?,
                    })
                },
            )
            .optional()?;
        let Some(meta) = row else {
            return Ok(false);
        };
        tx.execute(
            "INSERT INTO v1_devices (
                id, token_hash, label, created_at, revoked_at, device_key_hash, sync_token_id,
                kind, platform, last_seen_at, last_ip
             ) VALUES (?1, ?2, ?3, ?4, NULL, ?5, NULL, ?6, ?7, ?4, ?8)",
            params![
                req.device_id,
                req.token_hash,
                meta.label,
                req.now_ms,
                meta.device_key_hash,
                meta.kind,
                meta.platform,
                meta.client_ip
            ],
        )?;
        tx.execute(
            "INSERT INTO v1_sync_tokens (id, token_hash, parent_device_id, name, created_at, revoked_at)
             VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
            params![
                req.sync_token_id,
                req.sync_token_hash,
                req.device_id,
                req.group_name,
                req.now_ms
            ],
        )?;
        tx.execute(
            "UPDATE v1_device_codes
             SET status = 'approved', device_id = ?2, issued_token = ?3, issued_sync_token = ?4
             WHERE user_code = ?1 AND status = 'pending'",
            params![
                req.user_code,
                req.device_id,
                req.raw_token,
                req.raw_sync_token
            ],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub(crate) fn deny_v1_device_code(
        &self,
        user_code: &str,
        now_ms: i64,
    ) -> Result<bool, DbError> {
        let guard = self.lock_conn()?;
        let updated = guard.execute(
            "UPDATE v1_device_codes SET status = 'denied', issued_token = NULL, issued_sync_token = NULL
             WHERE user_code = ?1 AND status = 'pending' AND expires_at > ?2",
            params![user_code, now_ms],
        )?;
        Ok(updated > 0)
    }

    pub(crate) fn consume_v1_issued_token(
        &self,
        device_code: &str,
    ) -> Result<Option<(String, Option<String>)>, DbError> {
        let mut guard = self.lock_conn()?;
        let tx = guard.transaction()?;
        let row: Option<(Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT issued_token, issued_sync_token FROM v1_device_codes WHERE device_code = ?1 AND status = 'approved'",
                params![device_code],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let deleted = tx.execute(
            "DELETE FROM v1_device_codes WHERE device_code = ?1 AND status = 'approved'",
            params![device_code],
        )?;
        tx.commit()?;
        if deleted != 1 {
            return Ok(None);
        }
        let Some((tok, sync_tok)) = row else {
            return Ok(None);
        };
        let Some(token) = tok.filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        Ok(Some((token, sync_tok.filter(|s| !s.is_empty()))))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn insert_v1_device_code_replaces_prior_pending_for_same_device_key() {
        let db = BitlumenDb::open_in_memory().unwrap();
        let now = 1_000_000i64;
        db.insert_v1_device_code(&NewV1Code {
            device_code: "dc-1",
            user_code: "AAAA1111",
            label: "Living Room TV",
            device_key_hash: Some("hash-tv-1"),
            kind: Some("tv"),
            platform: Some("webos"),
            client_ip: Some("192.168.1.10"),
            expires_at: now + 300_000,
            created_at: now,
        })
        .unwrap();
        db.insert_v1_device_code(&NewV1Code {
            device_code: "dc-other",
            user_code: "BBBB2222",
            label: "Bedroom TV",
            device_key_hash: Some("hash-tv-2"),
            kind: Some("tv"),
            platform: Some("tizen"),
            client_ip: Some("192.168.1.11"),
            expires_at: now + 300_000,
            created_at: now + 50,
        })
        .unwrap();
        db.insert_v1_device_code(&NewV1Code {
            device_code: "dc-2",
            user_code: "CCCC3333",
            label: "Living Room TV",
            device_key_hash: Some("hash-tv-1"),
            kind: Some("tv"),
            platform: Some("webos"),
            client_ip: Some("192.168.1.10"),
            expires_at: now + 300_000,
            created_at: now + 100,
        })
        .unwrap();

        let pending = db.list_pending_v1_codes(now + 100).unwrap();
        let codes: Vec<&str> = pending.iter().map(|p| p.user_code.as_str()).collect();
        assert_eq!(codes, vec!["CCCC3333", "BBBB2222"]);
        assert_eq!(pending[0].is_lan, Some(true));
        assert_eq!(pending[0].device_key_tag.as_deref(), Some("hash"));
        assert!(db.find_v1_code_by_device_code("dc-1").unwrap().is_none());
    }

    #[test]
    fn duplicate_user_code_and_atomic_one_time_token_consumption() {
        let db = BitlumenDb::open_in_memory().unwrap();
        let now = 2_000_000i64;
        db.insert_v1_device_code(&NewV1Code {
            device_code: "dc-a",
            user_code: "4279",
            label: "TV A",
            device_key_hash: None,
            kind: None,
            platform: None,
            client_ip: None,
            expires_at: now + 300_000,
            created_at: now,
        })
        .unwrap();
        let dup = db.insert_v1_device_code(&NewV1Code {
            device_code: "dc-b",
            user_code: "4279",
            label: "TV B",
            device_key_hash: None,
            kind: None,
            platform: None,
            client_ip: None,
            expires_at: now + 300_000,
            created_at: now,
        });
        assert!(matches!(dup, Err(InsertCodeError::DuplicateUserCode)));

        let approved = db
            .approve_v1_device_code(&ApproveV1Code {
                user_code: "4279",
                device_id: "dev-a",
                token_hash: "th-a",
                raw_token: "tok-a",
                sync_token_id: "syn-a",
                sync_token_hash: "sth-a",
                raw_sync_token: "st-a",
                group_name: None,
                now_ms: now,
            })
            .unwrap();
        assert!(approved);
        let first = db.consume_v1_issued_token("dc-a").unwrap();
        assert_eq!(first, Some(("tok-a".to_string(), Some("st-a".to_string()))));
        assert_eq!(db.consume_v1_issued_token("dc-a").unwrap(), None);
    }
}

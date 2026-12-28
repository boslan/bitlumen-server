#![forbid(unsafe_code)]

use std::collections::HashMap;

use rusqlite::{params, Connection, OptionalExtension, Transaction};

use super::{
    device_key_tag, is_lan_ip, ClaimV1Device, V1DeviceAuthRow, V1DeviceGroupDto,
    V1DeviceSummaryDto, V1PendingCodeDto,
};
use crate::db::{BitlumenDb, DbError};

const ACTIVE_DEVICES_LIMIT: i64 = 500;

struct ActiveDeviceRow {
    id: String,
    label: String,
    kind: Option<String>,
    platform: Option<String>,
    created_at: i64,
    last_seen_at: Option<i64>,
    last_ip: Option<String>,
    device_key_hash: Option<String>,
    sync_token_id: Option<String>,
    group_sync_id: Option<String>,
    group_name: Option<String>,
    parent_device_id: Option<String>,
    sync_revoked_at: Option<i64>,
    sync_created_at: Option<i64>,
    parent_revoked_at: Option<i64>,
}

fn collect_active_devices_and_groups(
    conn: &Connection,
) -> Result<(Vec<V1DeviceSummaryDto>, Vec<V1DeviceGroupDto>), DbError> {
    let mut stmt = conn.prepare(
        "SELECT
            d.id, d.label, d.kind, d.platform, d.created_at, d.last_seen_at, d.last_ip,
            d.device_key_hash, d.sync_token_id,
            COALESCE(child_s.id, parent_s.id) AS group_sync_id,
            COALESCE(child_s.name, parent_s.name) AS group_name,
            COALESCE(child_s.parent_device_id, parent_s.parent_device_id) AS parent_device_id,
            COALESCE(child_s.revoked_at, parent_s.revoked_at) AS sync_revoked_at,
            COALESCE(child_s.created_at, parent_s.created_at) AS sync_created_at,
            pd.revoked_at AS parent_revoked_at
         FROM v1_devices d
         LEFT JOIN v1_sync_tokens child_s ON child_s.id = d.sync_token_id
         LEFT JOIN v1_sync_tokens parent_s ON parent_s.parent_device_id = d.id
         LEFT JOIN v1_devices pd ON pd.id = COALESCE(child_s.parent_device_id, parent_s.parent_device_id)
         WHERE d.revoked_at IS NULL
         ORDER BY COALESCE(d.last_seen_at, d.created_at) DESC, d.created_at DESC
         LIMIT ?1",
    )?;
    let rows = stmt.query_map(params![ACTIVE_DEVICES_LIMIT], |r| {
        Ok(ActiveDeviceRow {
            id: r.get(0)?,
            label: r.get(1)?,
            kind: r.get(2)?,
            platform: r.get(3)?,
            created_at: r.get(4)?,
            last_seen_at: r.get(5)?,
            last_ip: r.get(6)?,
            device_key_hash: r.get(7)?,
            sync_token_id: r.get(8)?,
            group_sync_id: r.get(9)?,
            group_name: r.get(10)?,
            parent_device_id: r.get(11)?,
            sync_revoked_at: r.get(12)?,
            sync_created_at: r.get(13)?,
            parent_revoked_at: r.get(14)?,
        })
    })?;

    let mut devices = Vec::new();
    let mut group_map: HashMap<String, V1DeviceGroupDto> = HashMap::new();
    for row_res in rows {
        let row = row_res?;
        let group_id = row
            .sync_token_id
            .clone()
            .or_else(|| row.group_sync_id.clone())
            .unwrap_or_else(|| row.id.clone());
        let activity = row.last_seen_at.unwrap_or(row.created_at);
        let has_sync = row.group_sync_id.is_some();
        let sync_active =
            has_sync && row.sync_revoked_at.is_none() && row.parent_revoked_at.is_none();

        let entry = group_map
            .entry(group_id.clone())
            .or_insert_with(|| V1DeviceGroupDto {
                id: group_id.clone(),
                name: row.group_name.clone(),
                parent_device_id: row.parent_device_id.clone(),
                sync_active,
                can_rename: has_sync,
                created_at: row.sync_created_at.unwrap_or(row.created_at),
                last_seen_at: activity,
            });
        if activity > entry.last_seen_at {
            entry.last_seen_at = activity;
        }
        if row.created_at < entry.created_at {
            entry.created_at = row.created_at;
        }

        let via = if row.sync_token_id.is_some() {
            "sync".to_string()
        } else {
            "code".to_string()
        };
        let is_lan = is_lan_ip(row.last_ip.as_deref());
        let tag = device_key_tag(row.device_key_hash.as_deref());
        devices.push(V1DeviceSummaryDto {
            id: row.id,
            label: row.label,
            kind: row.kind,
            platform: row.platform,
            created_at: row.created_at,
            last_seen_at: row.last_seen_at,
            last_ip: row.last_ip,
            is_lan,
            group_id,
            via,
            device_key_tag: tag,
        });
    }

    let mut groups: Vec<V1DeviceGroupDto> = group_map.into_values().collect();
    groups.sort_by(|a, b| {
        b.last_seen_at
            .cmp(&a.last_seen_at)
            .then_with(|| b.created_at.cmp(&a.created_at))
    });
    Ok((devices, groups))
}

fn revoke_group_in_tx(tx: &Transaction<'_>, group_id: &str, now_ms: i64) -> Result<usize, DbError> {
    let parent_id: Option<String> = tx
        .query_row(
            "SELECT parent_device_id FROM v1_sync_tokens WHERE id = ?1",
            params![group_id],
            |r| r.get(0),
        )
        .optional()?;
    let updated = match parent_id {
        Some(pid) => {
            tx.execute(
                "UPDATE v1_sync_tokens SET revoked_at = ?2 WHERE id = ?1 AND revoked_at IS NULL",
                params![group_id, now_ms],
            )?;
            tx.execute(
                "UPDATE v1_devices SET revoked_at = ?2
                 WHERE (id = ?3 OR sync_token_id = ?1) AND revoked_at IS NULL",
                params![group_id, now_ms, pid],
            )?
        }
        None => tx.execute(
            "UPDATE v1_devices SET revoked_at = ?2 WHERE id = ?1 AND revoked_at IS NULL",
            params![group_id, now_ms],
        )?,
    };
    Ok(updated)
}

impl BitlumenDb {
    pub(crate) fn claim_v1_device_by_sync_token(
        &self,
        req: &ClaimV1Device<'_>,
    ) -> Result<Option<String>, DbError> {
        let mut guard = self.lock_conn()?;
        let tx = guard.transaction()?;
        let sync_row: Option<(String, String, Option<i64>)> = tx
            .query_row(
                "SELECT id, parent_device_id, revoked_at FROM v1_sync_tokens WHERE token_hash = ?1",
                params![req.sync_token_hash],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((sync_id, parent_id, revoked_at)) = sync_row else {
            return Ok(None);
        };
        if revoked_at.is_some() {
            return Ok(None);
        }
        let parent_active: Option<i64> = tx
            .query_row(
                "SELECT CASE WHEN revoked_at IS NULL THEN 1 ELSE 0 END FROM v1_devices WHERE id = ?1",
                params![parent_id],
                |r| r.get(0),
            )
            .optional()?;
        if parent_active != Some(1) {
            return Ok(None);
        }

        if let Some(dkh) = req.device_key_hash {
            let existing_id: Option<String> = tx
                .query_row(
                    "SELECT id FROM v1_devices
                     WHERE (sync_token_id = ?1 OR id = ?3) AND device_key_hash = ?2 AND revoked_at IS NULL
                     LIMIT 1",
                    params![sync_id, dkh, parent_id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(dev_id) = existing_id {
                tx.execute(
                    "UPDATE v1_devices
                     SET token_hash = ?1, label = ?2,
                         kind = COALESCE(?4, kind),
                         platform = COALESCE(?5, platform),
                         last_seen_at = ?6,
                         last_ip = COALESCE(?7, last_ip)
                     WHERE id = ?3",
                    params![
                        req.token_hash,
                        req.label,
                        dev_id,
                        req.kind,
                        req.platform,
                        req.now_ms,
                        req.client_ip
                    ],
                )?;
                tx.commit()?;
                return Ok(Some(dev_id));
            }
        }

        tx.execute(
            "INSERT INTO v1_devices (
                id, token_hash, label, created_at, revoked_at, device_key_hash, sync_token_id,
                kind, platform, last_seen_at, last_ip
             ) VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7, ?8, ?4, ?9)",
            params![
                req.device_id,
                req.token_hash,
                req.label,
                req.now_ms,
                req.device_key_hash,
                sync_id,
                req.kind,
                req.platform,
                req.client_ip
            ],
        )?;
        tx.commit()?;
        Ok(Some(req.device_id.to_string()))
    }

    pub(crate) fn find_v1_device_by_token_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<V1DeviceAuthRow>, DbError> {
        let guard = self.lock_conn()?;
        guard
            .query_row(
                "SELECT id, label, revoked_at, last_seen_at, last_ip
                 FROM v1_devices WHERE token_hash = ?1",
                params![token_hash],
                |r| {
                    Ok(V1DeviceAuthRow {
                        id: r.get(0)?,
                        label: r.get(1)?,
                        revoked_at: r.get(2)?,
                        last_seen_at: r.get(3)?,
                        last_ip: r.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub(crate) fn touch_v1_device_activity(
        &self,
        id: &str,
        now_ms: i64,
        last_ip: Option<&str>,
    ) -> Result<(), DbError> {
        let guard = self.lock_conn()?;
        guard.execute(
            "UPDATE v1_devices
             SET last_seen_at = ?2, last_ip = COALESCE(?3, last_ip)
             WHERE id = ?1 AND revoked_at IS NULL",
            params![id, now_ms, last_ip],
        )?;
        Ok(())
    }

    pub(crate) fn list_pending_v1_codes(
        &self,
        now_ms: i64,
    ) -> Result<Vec<V1PendingCodeDto>, DbError> {
        let guard = self.lock_conn()?;
        let mut stmt = guard.prepare(
            "SELECT user_code, label, kind, platform, client_ip, device_key_hash, expires_at, created_at
             FROM v1_device_codes
             WHERE status = 'pending' AND expires_at > ?1
             ORDER BY created_at DESC LIMIT 32",
        )?;
        let rows = stmt.query_map(params![now_ms], |r| {
            let client_ip: Option<String> = r.get(4)?;
            let dkh: Option<String> = r.get(5)?;
            Ok(V1PendingCodeDto {
                user_code: r.get(0)?,
                label: r.get(1)?,
                kind: r.get(2)?,
                platform: r.get(3)?,
                is_lan: is_lan_ip(client_ip.as_deref()),
                last_ip: client_ip,
                device_key_tag: device_key_tag(dkh.as_deref()),
                expires_at: r.get(6)?,
                created_at: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub(crate) fn list_v1_devices_and_groups(
        &self,
    ) -> Result<(Vec<V1DeviceSummaryDto>, Vec<V1DeviceGroupDto>), DbError> {
        let guard = self.lock_conn()?;
        collect_active_devices_and_groups(&guard)
    }

    pub(crate) fn rename_v1_group(
        &self,
        group_id: &str,
        name: Option<&str>,
    ) -> Result<bool, DbError> {
        let guard = self.lock_conn()?;
        let updated = guard.execute(
            "UPDATE v1_sync_tokens SET name = ?2 WHERE id = ?1",
            params![group_id, name],
        )?;
        Ok(updated > 0)
    }

    pub(crate) fn revoke_v1_device(&self, id: &str, now_ms: i64) -> Result<bool, DbError> {
        let guard = self.lock_conn()?;
        let updated = guard.execute(
            "UPDATE v1_devices SET revoked_at = ?2 WHERE id = ?1 AND revoked_at IS NULL",
            params![id, now_ms],
        )?;
        Ok(updated > 0)
    }

    pub(crate) fn revoke_v1_device_and_sync_tokens(
        &self,
        id: &str,
        now_ms: i64,
    ) -> Result<bool, DbError> {
        let mut guard = self.lock_conn()?;
        let tx = guard.transaction()?;
        let updated = tx.execute(
            "UPDATE v1_devices SET revoked_at = ?2 WHERE id = ?1 AND revoked_at IS NULL",
            params![id, now_ms],
        )?;
        if updated > 0 {
            tx.execute(
                "UPDATE v1_sync_tokens SET revoked_at = ?2
                 WHERE parent_device_id = ?1 AND revoked_at IS NULL",
                params![id, now_ms],
            )?;
        }
        tx.commit()?;
        Ok(updated > 0)
    }

    pub(crate) fn revoke_v1_group(&self, group_id: &str, now_ms: i64) -> Result<usize, DbError> {
        let mut guard = self.lock_conn()?;
        let tx = guard.transaction()?;
        let updated = revoke_group_in_tx(&tx, group_id, now_ms)?;
        tx.commit()?;
        Ok(updated)
    }

    pub(crate) fn revoke_v1_inactive_devices(
        &self,
        cutoff_ms: i64,
        now_ms: i64,
    ) -> Result<usize, DbError> {
        let mut guard = self.lock_conn()?;
        let tx = guard.transaction()?;
        let (_, groups) = collect_active_devices_and_groups(&tx)?;
        let mut revoked = 0usize;
        for group in groups {
            if group.last_seen_at < cutoff_ms {
                revoked += revoke_group_in_tx(&tx, &group.id, now_ms)?;
            }
        }
        tx.commit()?;
        Ok(revoked)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::*;

    #[test]
    fn groups_devices_by_sync_token_supports_rename_and_group_revoke() {
        let db = BitlumenDb::open_in_memory().unwrap();
        let t0 = 1_000_000i64;

        db.insert_v1_device_code(&NewV1Code {
            device_code: "dc-a",
            user_code: "AAAA1111",
            label: "LG TV",
            device_key_hash: Some("aaaa1111bbbb"),
            kind: Some("tv"),
            platform: Some("webos"),
            client_ip: Some("192.168.1.50"),
            expires_at: t0 + 300_000,
            created_at: t0,
        })
        .unwrap();
        assert!(db
            .approve_v1_device_code(&ApproveV1Code {
                user_code: "AAAA1111",
                device_id: "dev-parent-a",
                token_hash: "th-parent-a",
                raw_token: "raw-parent-a",
                sync_token_id: "sync-a",
                sync_token_hash: "sh-a",
                raw_sync_token: "raw-sync-a",
                group_name: Some("Богдан"),
                now_ms: t0 + 10,
            })
            .unwrap());

        db.claim_v1_device_by_sync_token(&ClaimV1Device {
            sync_token_hash: "sh-a",
            device_id: "dev-ff-a",
            token_hash: "th-ff-a",
            label: "Firefox · macOS",
            device_key_hash: Some("ff0122334455"),
            kind: Some("desktop"),
            platform: Some("web"),
            client_ip: Some("192.168.1.60"),
            now_ms: t0 + 20,
        })
        .unwrap();

        // Second group shares the same Firefox device_key_hash across accounts.
        db.insert_v1_device_code(&NewV1Code {
            device_code: "dc-b",
            user_code: "BBBB2222",
            label: "Firefox · macOS",
            device_key_hash: Some("ff0122334455"),
            kind: Some("desktop"),
            platform: Some("web"),
            client_ip: Some("203.0.113.5"),
            expires_at: t0 + 300_000,
            created_at: t0 + 30,
        })
        .unwrap();
        assert!(db
            .approve_v1_device_code(&ApproveV1Code {
                user_code: "BBBB2222",
                device_id: "dev-ff-b",
                token_hash: "th-ff-b",
                raw_token: "raw-ff-b",
                sync_token_id: "sync-b",
                sync_token_hash: "sh-b",
                raw_sync_token: "raw-sync-b",
                group_name: None,
                now_ms: t0 + 40,
            })
            .unwrap());

        let (devices, groups) = db.list_v1_devices_and_groups().unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(devices.len(), 3);
        let ga = groups.iter().find(|g| g.id == "sync-a").unwrap();
        assert_eq!(ga.name.as_deref(), Some("Богдан"));
        assert!(ga.sync_active && ga.can_rename);

        let ff_tags: Vec<&str> = devices
            .iter()
            .filter(|d| d.label == "Firefox · macOS")
            .filter_map(|d| d.device_key_tag.as_deref())
            .collect();
        assert_eq!(ff_tags, vec!["ff01", "ff01"]);

        assert!(db.rename_v1_group("sync-b", Some("Тест")).unwrap());
        assert!(db.rename_v1_group("sync-a", None).unwrap());
        let (_, groups_after) = db.list_v1_devices_and_groups().unwrap();
        assert_eq!(
            groups_after
                .iter()
                .find(|g| g.id == "sync-b")
                .unwrap()
                .name
                .as_deref(),
            Some("Тест")
        );
        assert!(groups_after
            .iter()
            .find(|g| g.id == "sync-a")
            .unwrap()
            .name
            .is_none());

        assert_eq!(db.revoke_v1_group("sync-a", t0 + 100).unwrap(), 2);
        let (rem_devices, rem_groups) = db.list_v1_devices_and_groups().unwrap();
        assert_eq!(rem_groups.len(), 1);
        assert_eq!(rem_devices.len(), 1);
        assert_eq!(rem_devices[0].id, "dev-ff-b");
    }

    #[test]
    fn prune_inactive_groups_preserves_groups_with_active_child_and_touches_activity() {
        let db = BitlumenDb::open_in_memory().unwrap();
        let old = 1_000_000i64;
        let fresh = old + 20 * 86_400_000i64;
        let cutoff = fresh - 14 * 86_400_000i64;

        // Group 1: stale parent, fresh child -> must stay intact.
        db.insert_v1_device_code(&NewV1Code {
            device_code: "dc-1",
            user_code: "1111AAAA",
            label: "Old TV",
            device_key_hash: None,
            kind: Some("tv"),
            platform: None,
            client_ip: None,
            expires_at: old + 300_000,
            created_at: old,
        })
        .unwrap();
        db.approve_v1_device_code(&ApproveV1Code {
            user_code: "1111AAAA",
            device_id: "dev-p1",
            token_hash: "th-p1",
            raw_token: "raw-p1",
            sync_token_id: "sync-1",
            sync_token_hash: "sh-1",
            raw_sync_token: "raw-s1",
            group_name: Some("Keep"),
            now_ms: old,
        })
        .unwrap();
        db.claim_v1_device_by_sync_token(&ClaimV1Device {
            sync_token_hash: "sh-1",
            device_id: "dev-c1",
            token_hash: "th-c1",
            label: "Phone",
            device_key_hash: None,
            kind: Some("phone"),
            platform: None,
            client_ip: Some("10.0.0.5"),
            now_ms: old,
        })
        .unwrap();
        db.touch_v1_device_activity("dev-c1", fresh, Some("10.0.0.6"))
            .unwrap();
        let authed = db.find_v1_device_by_token_hash("th-c1").unwrap().unwrap();
        assert_eq!(authed.last_seen_at, Some(fresh));
        assert_eq!(authed.last_ip.as_deref(), Some("10.0.0.6"));

        // Group 2: completely stale -> pruned.
        db.insert_v1_device_code(&NewV1Code {
            device_code: "dc-2",
            user_code: "2222BBBB",
            label: "Old Browser",
            device_key_hash: None,
            kind: Some("desktop"),
            platform: None,
            client_ip: None,
            expires_at: old + 300_000,
            created_at: old,
        })
        .unwrap();
        db.approve_v1_device_code(&ApproveV1Code {
            user_code: "2222BBBB",
            device_id: "dev-p2",
            token_hash: "th-p2",
            raw_token: "raw-p2",
            sync_token_id: "sync-2",
            sync_token_hash: "sh-2",
            raw_sync_token: "raw-s2",
            group_name: None,
            now_ms: old,
        })
        .unwrap();

        let pruned = db.revoke_v1_inactive_devices(cutoff, fresh).unwrap();
        assert_eq!(pruned, 1);
        let (devices, groups) = db.list_v1_devices_and_groups().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].id, "sync-1");
        assert_eq!(devices.len(), 2);
    }
}

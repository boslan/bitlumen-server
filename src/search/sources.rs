use std::collections::HashSet;

use axum::http::StatusCode;
use serde_json::{json, Map, Value};
use url::Url;

use crate::config::AppConfig;
use crate::db::{BitlumenSettings, CustomSearchSource};
use crate::types::is_http_or_https;
use crate::SearchRouteState;

use super::flavour::normalize_indexer_base;
use super::{non_empty_trimmed, public_source_views, resolve_all_sources, PublicSourceView};

struct ParsedSourceInput {
    id: Option<String>,
    name: String,
    kind: String,
    url: String,
    api_key: Option<String>,
    clear_api_key: bool,
}

#[derive(Default)]
struct PatchOutcome {
    patch: Map<String, Value>,
    custom_changed: bool,
    disabled_changed: bool,
    explicit_disabled: bool,
}

pub(super) async fn apply_sources_patch(
    st: &SearchRouteState,
    obj: &Map<String, Value>,
) -> Result<(Vec<PublicSourceView>, Vec<String>), (StatusCode, String)> {
    let mut settings = st
        .db
        .run_blocking(|db| db.get_settings())
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to read settings: {e}"),
            )
        })?;
    let mut out = PatchOutcome::default();
    apply_patch_operations(&st.cfg, &mut settings, obj, &mut out)?;

    let patch_val = Value::Object(out.patch);
    let updated = st
        .db
        .run_blocking(move |db| db.patch_settings(&patch_val))
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to save sources: {e}"),
            )
        })?;
    st.search.clear_flavour_cache();
    Ok((
        public_source_views(&st.cfg, &updated),
        updated.disabled_source_ids,
    ))
}

fn apply_patch_operations(
    cfg: &AppConfig,
    settings: &mut BitlumenSettings,
    obj: &Map<String, Value>,
    out: &mut PatchOutcome,
) -> Result<(), (StatusCode, String)> {
    if let Some(add_val) = obj.get("addSource") {
        let add_obj = add_val
            .as_object()
            .ok_or_else(|| bad_req("addSource must be an object"))?;
        apply_add_source(cfg, settings, add_obj, out)?;
    }
    if let Some(upd_val) = obj.get("updateSource") {
        let upd_obj = upd_val
            .as_object()
            .ok_or_else(|| bad_req("updateSource must be an object"))?;
        apply_update_source(cfg, settings, upd_obj, out)?;
    }
    if let Some(remove_id) = obj.get("removeSourceId").and_then(Value::as_str) {
        apply_remove_source(settings, remove_id, out)?;
    }
    if let Some(disabled_arr) = obj.get("disabledSourceIds").and_then(Value::as_array) {
        let ids: Vec<String> = disabled_arr
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect();
        for cs in &mut settings.custom_sources {
            if !cs.enabled && !ids.iter().any(|d| d == &cs.id) {
                cs.enabled = true;
                out.custom_changed = true;
            }
        }
        out.patch.insert("disabledSourceIds".into(), json!(ids));
        out.explicit_disabled = true;
    }
    if out.disabled_changed && !out.explicit_disabled {
        out.patch.insert(
            "disabledSourceIds".into(),
            json!(settings.disabled_source_ids),
        );
    }
    if out.custom_changed {
        out.patch
            .insert("customSources".into(), json!(settings.custom_sources));
    }
    Ok(())
}

fn apply_add_source(
    cfg: &AppConfig,
    settings: &mut BitlumenSettings,
    add_obj: &Map<String, Value>,
    out: &mut PatchOutcome,
) -> Result<(), (StatusCode, String)> {
    let input = parse_source_input(add_obj)?;
    ensure_unique_url(cfg, settings, &input.url, input.id.as_deref())?;
    if let Some(ref given_id) = input.id {
        if matches!(given_id.as_str(), "env" | "jackett" | "prowlarr") {
            return Err(bad_req("reserved source id"));
        }
        if let Some(existing) = settings
            .custom_sources
            .iter_mut()
            .find(|s| s.id == *given_id)
        {
            update_custom_slot(existing, input);
            out.custom_changed = true;
            return Ok(());
        }
    }

    let id = input
        .id
        .clone()
        .unwrap_or_else(|| next_custom_source_id(&settings.custom_sources));
    let api_key = (!input.clear_api_key)
        .then(|| input.api_key.clone())
        .flatten();
    settings
        .custom_sources
        .push(make_custom_source(id, input, api_key));
    out.custom_changed = true;
    Ok(())
}

fn make_custom_source(
    id: String,
    input: ParsedSourceInput,
    api_key: Option<String>,
) -> CustomSearchSource {
    CustomSearchSource {
        id,
        name: input.name,
        kind: input.kind,
        url: input.url,
        api_key,
        enabled: true,
        origin: "owner".to_string(),
    }
}

fn apply_update_source(
    cfg: &AppConfig,
    settings: &mut BitlumenSettings,
    upd_obj: &Map<String, Value>,
    out: &mut PatchOutcome,
) -> Result<(), (StatusCode, String)> {
    let input = parse_source_input(upd_obj)?;
    let id = input
        .id
        .clone()
        .ok_or_else(|| bad_req("source id is required"))?;
    if id == "env" {
        return Err(bad_req("environment search source cannot be edited"));
    }
    ensure_unique_url(cfg, settings, &input.url, Some(&id))?;
    if id == "jackett" || id == "prowlarr" {
        return update_builtin_source(settings, &id, input, out);
    }
    let Some(existing) = settings.custom_sources.iter_mut().find(|s| s.id == id) else {
        return Err(api_err(StatusCode::NOT_FOUND, "source not found"));
    };
    update_custom_slot(existing, input);
    out.custom_changed = true;
    Ok(())
}

fn update_builtin_source(
    settings: &mut BitlumenSettings,
    id: &str,
    input: ParsedSourceInput,
    out: &mut PatchOutcome,
) -> Result<(), (StatusCode, String)> {
    let (default_name, default_kind, url_field, key_field) = if id == "jackett" {
        ("Jackett", "jackett", "jackettUrl", "jackettKey")
    } else {
        ("Prowlarr", "prowlarr", "prowlarrUrl", "prowlarrKey")
    };
    let (cur_url, cur_key) = if id == "jackett" {
        (&mut settings.jackett_url, &mut settings.jackett_key)
    } else {
        (&mut settings.prowlarr_url, &mut settings.prowlarr_key)
    };
    if cur_url.trim().is_empty() {
        return Err(api_err(StatusCode::NOT_FOUND, "source not found"));
    }
    let next_key = if input.clear_api_key {
        String::new()
    } else {
        input.api_key.clone().unwrap_or_else(|| cur_key.clone())
    };
    if input.name == default_name && input.kind == default_kind {
        *cur_url = input.url.clone();
        *cur_key = next_key.clone();
        out.patch.insert(url_field.into(), json!(input.url));
        out.patch.insert(key_field.into(), json!(next_key));
        return Ok(());
    }

    // Name or protocol changed away from the built-in direct slot: promote to customSources.
    clear_direct_slot(cur_url, cur_key, &mut out.patch, (url_field, key_field));
    let new_id = next_custom_source_id(&settings.custom_sources);
    let api_key = non_empty_trimmed(Some(&next_key));
    settings
        .custom_sources
        .push(make_custom_source(new_id.clone(), input, api_key));
    out.custom_changed = true;
    if replace_disabled_id(&mut settings.disabled_source_ids, id, &new_id) {
        out.disabled_changed = true;
    }
    Ok(())
}

fn clear_direct_slot(
    url: &mut String,
    key: &mut String,
    patch: &mut Map<String, Value>,
    fields: (&str, &str),
) {
    url.clear();
    key.clear();
    patch.insert(fields.0.into(), json!(""));
    patch.insert(fields.1.into(), json!(""));
}

fn apply_remove_source(
    settings: &mut BitlumenSettings,
    raw_remove_id: &str,
    out: &mut PatchOutcome,
) -> Result<(), (StatusCode, String)> {
    let remove_id = raw_remove_id.trim();
    if remove_id.is_empty() {
        return Ok(());
    }
    match remove_id {
        "env" => return Err(bad_req("environment search source cannot be removed")),
        "jackett" => clear_direct_slot(
            &mut settings.jackett_url,
            &mut settings.jackett_key,
            &mut out.patch,
            ("jackettUrl", "jackettKey"),
        ),
        "prowlarr" => clear_direct_slot(
            &mut settings.prowlarr_url,
            &mut settings.prowlarr_key,
            &mut out.patch,
            ("prowlarrUrl", "prowlarrKey"),
        ),
        _ => {
            let before = settings.custom_sources.len();
            settings.custom_sources.retain(|s| s.id != remove_id);
            out.custom_changed |= settings.custom_sources.len() != before;
        }
    }
    let before_disabled = settings.disabled_source_ids.len();
    settings
        .disabled_source_ids
        .retain(|id| id.trim() != remove_id);
    out.disabled_changed |= settings.disabled_source_ids.len() != before_disabled;
    Ok(())
}

fn update_custom_slot(slot: &mut CustomSearchSource, input: ParsedSourceInput) {
    slot.name = input.name;
    slot.kind = input.kind;
    slot.url = input.url;
    if input.clear_api_key {
        slot.api_key = None;
    } else if let Some(key) = input.api_key {
        slot.api_key = Some(key);
    }
}

fn replace_disabled_id(ids: &mut Vec<String>, old_id: &str, new_id: &str) -> bool {
    let before = ids.len();
    ids.retain(|id| id.trim() != old_id);
    if ids.len() == before {
        return false;
    }
    if !ids.iter().any(|id| id == new_id) {
        ids.push(new_id.to_string());
    }
    true
}

fn read_trimmed_str(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parse_source_input(obj: &Map<String, Value>) -> Result<ParsedSourceInput, (StatusCode, String)> {
    let raw_url = obj
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let normalized = normalize_indexer_base(raw_url);
    let parsed = Url::parse(&normalized).map_err(|_| bad_req("invalid source URL"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(bad_req("source URL must use http or https"));
    }
    let clear_api_key = match obj.get("clearApiKey") {
        None => false,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| bad_req("clearApiKey must be a boolean"))?,
    };
    let name = read_trimmed_str(obj, "name")
        .unwrap_or_else(|| parsed.host_str().unwrap_or("Indexer").to_string());
    let kind = read_trimmed_str(obj, "kind").unwrap_or_else(|| "auto".to_string());
    Ok(ParsedSourceInput {
        id: read_trimmed_str(obj, "id"),
        name,
        kind,
        url: raw_url.to_string(),
        api_key: read_trimmed_str(obj, "apiKey"),
        clear_api_key,
    })
}

fn canonical_source_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let with_scheme = if is_http_or_https(trimmed) {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    let mut parsed = Url::parse(&with_scheme)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))?;
    parsed.set_fragment(None);
    let clean_path = parsed.path().trim_end_matches('/').to_string();
    parsed.set_path(&clean_path);
    Some(parsed.to_string().trim_end_matches('/').to_string())
}

fn current_source_url<'a>(settings: &'a BitlumenSettings, id: &str) -> Option<&'a str> {
    match id {
        "jackett" => Some(settings.jackett_url.as_str()).filter(|s| !s.trim().is_empty()),
        "prowlarr" => Some(settings.prowlarr_url.as_str()).filter(|s| !s.trim().is_empty()),
        _ => settings
            .custom_sources
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.url.as_str()),
    }
}

fn ensure_unique_url(
    cfg: &AppConfig,
    settings: &BitlumenSettings,
    target_url: &str,
    ignore_id: Option<&str>,
) -> Result<(), (StatusCode, String)> {
    let Some(target) = canonical_source_url(target_url) else {
        return Ok(());
    };
    if ignore_id
        .and_then(|id| current_source_url(settings, id))
        .and_then(canonical_source_url)
        .is_some_and(|cur| cur == target)
    {
        return Ok(());
    }
    let dup = resolve_all_sources(cfg, settings)
        .into_iter()
        .filter(|s| ignore_id != Some(s.id.as_str()))
        .filter_map(|s| canonical_source_url(&s.url))
        .any(|u| u == target);
    if dup {
        return Err(bad_req("source with this URL already exists"));
    }
    Ok(())
}

fn api_err(status: StatusCode, msg: &str) -> (StatusCode, String) {
    (status, msg.to_string())
}

fn bad_req(msg: &str) -> (StatusCode, String) {
    api_err(StatusCode::BAD_REQUEST, msg)
}

fn next_custom_source_id(existing: &[CustomSearchSource]) -> String {
    let used: HashSet<&str> = existing.iter().map(|s| s.id.as_str()).collect();
    (1usize..)
        .map(|n| format!("custom-{n}"))
        .find(|candidate| !used.contains(candidate.as_str()))
        .unwrap_or_default()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    fn test_cfg() -> AppConfig {
        AppConfig::default()
    }

    #[test]
    fn canonical_url_merges_trailing_slash_and_keeps_distinct_feed_paths() {
        assert_eq!(
            canonical_source_url("HTTP://127.0.0.1:9117/"),
            canonical_source_url("http://127.0.0.1:9117")
        );
        assert_ne!(
            canonical_source_url("http://127.0.0.1:9117/api/v2.0/indexers/a"),
            canonical_source_url("http://127.0.0.1:9117/api/v2.0/indexers/b")
        );
    }

    #[test]
    fn remove_builtin_and_custom_sources_and_prune_disabled() {
        let cfg = test_cfg();
        let mut settings = BitlumenSettings {
            jackett_url: "http://127.0.0.1:9117".into(),
            jackett_key: "jk-secret".into(),
            prowlarr_url: "http://127.0.0.1:9696".into(),
            prowlarr_key: "pr-secret".into(),
            custom_sources: vec![CustomSearchSource {
                id: "custom-1".into(),
                name: "Torznab".into(),
                kind: "torznab".into(),
                url: "http://127.0.0.1:9118/api".into(),
                api_key: Some("tz-key".into()),
                enabled: true,
                origin: "owner".into(),
            }],
            disabled_source_ids: vec!["jackett".into(), "custom-1".into()],
            ..BitlumenSettings::default()
        };

        let mut out = PatchOutcome::default();
        let err = apply_patch_operations(
            &cfg,
            &mut settings,
            json!({ "removeSourceId": "env" }).as_object().unwrap(),
            &mut out,
        )
        .unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_REQUEST);

        let mut out = PatchOutcome::default();
        apply_patch_operations(
            &cfg,
            &mut settings,
            json!({ "removeSourceId": "jackett" }).as_object().unwrap(),
            &mut out,
        )
        .unwrap();
        assert!(settings.jackett_url.is_empty());
        assert!(settings.jackett_key.is_empty());
        assert_eq!(out.patch["jackettUrl"], json!(""));
        assert_eq!(out.patch["jackettKey"], json!(""));
        assert_eq!(settings.disabled_source_ids, vec!["custom-1".to_string()]);
        assert_eq!(out.patch["disabledSourceIds"], json!(["custom-1"]));

        let mut out = PatchOutcome::default();
        apply_patch_operations(
            &cfg,
            &mut settings,
            json!({ "removeSourceId": "custom-1" }).as_object().unwrap(),
            &mut out,
        )
        .unwrap();
        assert!(settings.custom_sources.is_empty());
        assert!(settings.disabled_source_ids.is_empty());
    }

    #[test]
    fn update_custom_source_preserves_order_and_rejects_dups() {
        let cfg = test_cfg();
        let mut settings = BitlumenSettings {
            custom_sources: vec![
                CustomSearchSource {
                    id: "custom-1".into(),
                    name: "First".into(),
                    kind: "torznab".into(),
                    url: "http://127.0.0.1:9118/api".into(),
                    api_key: Some("k1".into()),
                    enabled: true,
                    origin: "owner".into(),
                },
                CustomSearchSource {
                    id: "custom-2".into(),
                    name: "Second".into(),
                    kind: "prowlarr".into(),
                    url: "http://127.0.0.1:9696".into(),
                    api_key: None,
                    enabled: false,
                    origin: "owner".into(),
                },
            ],
            ..BitlumenSettings::default()
        };

        let mut out = PatchOutcome::default();
        apply_patch_operations(
            &cfg,
            &mut settings,
            json!({
                "updateSource": {
                    "id": "custom-1",
                    "name": "First Edited",
                    "kind": "jackett",
                    "url": "http://127.0.0.1:9118/api/v2"
                }
            })
            .as_object()
            .unwrap(),
            &mut out,
        )
        .unwrap();
        assert_eq!(settings.custom_sources[0].id, "custom-1");
        assert_eq!(settings.custom_sources[0].name, "First Edited");
        assert_eq!(settings.custom_sources[0].kind, "jackett");
        assert_eq!(settings.custom_sources[0].api_key.as_deref(), Some("k1"));
        assert_eq!(settings.custom_sources[1].id, "custom-2");

        let mut out = PatchOutcome::default();
        let dup_err = apply_patch_operations(
            &cfg,
            &mut settings,
            json!({
                "updateSource": {
                    "id": "custom-1",
                    "name": "Dup",
                    "kind": "prowlarr",
                    "url": "http://127.0.0.1:9696/"
                }
            })
            .as_object()
            .unwrap(),
            &mut out,
        )
        .unwrap_err();
        assert_eq!(dup_err.0, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn update_builtin_source_in_place_and_promotes_on_rename() {
        let cfg = test_cfg();
        let mut settings = BitlumenSettings {
            jackett_url: "http://127.0.0.1:9117".into(),
            jackett_key: "jk-secret".into(),
            ..BitlumenSettings::default()
        };

        let mut out = PatchOutcome::default();
        apply_patch_operations(
            &cfg,
            &mut settings,
            json!({
                "updateSource": {
                    "id": "jackett",
                    "name": "Jackett",
                    "kind": "jackett",
                    "url": "http://127.0.0.1:9119"
                }
            })
            .as_object()
            .unwrap(),
            &mut out,
        )
        .unwrap();
        assert_eq!(settings.jackett_url, "http://127.0.0.1:9119");
        assert_eq!(settings.jackett_key, "jk-secret");

        let mut out = PatchOutcome::default();
        apply_patch_operations(
            &cfg,
            &mut settings,
            json!({
                "updateSource": {
                    "id": "jackett",
                    "name": "Home Jackett",
                    "kind": "jackett",
                    "url": "http://127.0.0.1:9119"
                }
            })
            .as_object()
            .unwrap(),
            &mut out,
        )
        .unwrap();
        assert!(settings.jackett_url.is_empty());
        assert!(settings.jackett_key.is_empty());
        assert_eq!(settings.custom_sources.len(), 1);
        assert_eq!(settings.custom_sources[0].name, "Home Jackett");
        assert_eq!(
            settings.custom_sources[0].api_key.as_deref(),
            Some("jk-secret")
        );
    }

    #[test]
    fn editing_legacy_duplicate_keeps_unchanged_url_and_enables_disabled_custom() {
        let cfg = test_cfg();
        let mut settings = BitlumenSettings {
            jackett_url: "https://indexer.example.org".into(),
            custom_sources: vec![CustomSearchSource {
                id: "custom-1".into(),
                name: "Old".into(),
                kind: "jackett".into(),
                url: "https://indexer.example.org".into(),
                api_key: None,
                enabled: false,
                origin: "owner".into(),
            }],
            disabled_source_ids: vec!["custom-1".into()],
            ..BitlumenSettings::default()
        };

        let mut out = PatchOutcome::default();
        apply_patch_operations(
            &cfg,
            &mut settings,
            json!({
                "updateSource": {
                    "id": "custom-1",
                    "name": "Renamed",
                    "kind": "torznab",
                    "url": "https://indexer.example.org/"
                },
                "disabledSourceIds": []
            })
            .as_object()
            .unwrap(),
            &mut out,
        )
        .unwrap();
        assert_eq!(settings.custom_sources[0].name, "Renamed");
        assert_eq!(settings.custom_sources[0].kind, "torznab");
        assert!(settings.custom_sources[0].enabled);
    }
}

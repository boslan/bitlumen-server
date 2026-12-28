#![forbid(unsafe_code)]

use std::collections::HashMap;

use source_protocol::wire::SourceItem;

use crate::auth::{extract_info_hash, normalize_info_hash};
use crate::db::resolved_links::ResolvedLinkRow;
use crate::search::{extract_magnet_dn, SearchEnv, SearchKind, SearchQuery, SearchReleaseHit};

use super::enrich::{enrich_kept_from_hit, title_names_voices};
use super::episode_pick::format_episode_spec;
use super::hit_filter::hit_matches_resolve;
use super::match_kept::{infer_dynamic_range, infer_quality, infer_video_codec, ResolveParams};
use super::{now_ms, V1RouteState};

const MAX_V1_SOURCES: usize = 30;

pub(super) struct IndexerCollect<'a> {
    pub(super) seen_hashes: &'a mut HashMap<String, usize>,
    pub(super) sources: &'a mut Vec<SourceItem>,
}

fn build_indexer_hit(
    hit: &SearchReleaseHit,
    file_spec: &str,
    now_sec: i64,
    target: (String, &str),
) -> (SourceItem, Option<ResolvedLinkRow>) {
    let (hash, link) = target;
    let source_id = format!("{hash}:{file_spec}");
    let magnet_dn = hit.magnet.as_deref().and_then(extract_magnet_dn);
    let quality = infer_quality(&hit.title)
        .or(hit.quality)
        .or_else(|| magnet_dn.as_deref().and_then(infer_quality));
    let video_codec =
        infer_video_codec(&hit.title).or_else(|| magnet_dn.as_deref().and_then(infer_video_codec));
    let dr = infer_dynamic_range(&hit.title)
        .or_else(|| magnet_dn.as_deref().and_then(infer_dynamic_range))
        .or_else(|| hit.dynamic_range.clone());
    let voices = (!title_names_voices(&hit.title))
        .then(|| hit.voices.clone())
        .flatten();
    let row = (!link.is_empty()).then(|| ResolvedLinkRow {
        source_id: source_id.clone(),
        hash,
        file_spec: file_spec.to_string(),
        link: link.to_string(),
        title: hit.title.clone(),
        size_bytes: hit.size_bytes.min(i64::MAX as u64) as i64,
        quality: quality.map(i64::from),
        seeders: hit.seeders.min(i64::MAX as u64) as i64,
        peers: hit.peers.min(i64::MAX as u64) as i64,
        tracker: hit.tracker.clone(),
        voices_json: voices.as_ref().and_then(|v| serde_json::to_string(v).ok()),
        dynamic_range: dr.clone(),
        updated_at: now_sec,
    });
    let item = SourceItem {
        id: Some(source_id),
        url: None,
        pending: Some(true),
        variable_ingest: Some(true),
        protocol: Some("hls".to_string()),
        quality,
        label: Some(hit.title.clone()),
        size: Some(hit.size_bytes),
        container: Some("mkv".to_string()),
        video_codec,
        seeders: Some(hit.seeders),
        peers: Some(hit.peers),
        tracker: hit.tracker.clone(),
        dynamic_range: dr,
        voices,
        ..SourceItem::default()
    };
    (item, row)
}

pub(super) async fn append_indexer_sources(
    st: &V1RouteState,
    params: &ResolveParams,
    out: IndexerCollect<'_>,
) {
    let Some(first_title) = params.titles.first() else {
        return;
    };
    let search_q = match (params.media_type.as_str(), params.year) {
        ("movie", Some(y)) => format!("{first_title} {y}"),
        _ => first_title.clone(),
    };
    let env = SearchEnv {
        cfg: &st.cfg,
        db: &st.db,
        net: &st.net,
    };
    let kind = if params.media_type == "tv" {
        SearchKind::Tv
    } else {
        SearchKind::Movie
    };
    let hits = st
        .search
        .search_with_kind(
            &env,
            &SearchQuery {
                query: &search_q,
                source_filter: None,
                kind,
            },
        )
        .await;
    let file_spec = format_episode_spec(params.season, params.episode, params.absolute_episode);
    let now_sec = now_ms() / 1000;
    let mut rows_to_save = Vec::new();
    for hit in hits {
        if out.sources.len() >= MAX_V1_SOURCES {
            break;
        }
        if !hit_matches_resolve(&hit, params) {
            continue;
        }
        let Some(hash) = hit
            .hash
            .as_deref()
            .and_then(normalize_info_hash)
            .or_else(|| hit.magnet.as_deref().and_then(extract_info_hash))
        else {
            continue;
        };
        let link = hit.magnet.as_deref().or(hit.link.as_deref()).unwrap_or("");
        if !link.is_empty() {
            st.v1.remember_magnet(&hash, link);
        }
        if let Some(&idx) = out.seen_hashes.get(&hash) {
            if let Some(kept_item) = out.sources.get_mut(idx) {
                enrich_kept_from_hit(kept_item, &hit);
            }
            continue;
        }
        out.seen_hashes.insert(hash.clone(), out.sources.len());
        let (item, row) = build_indexer_hit(&hit, &file_spec, now_sec, (hash, link));
        if let Some(r) = row {
            rows_to_save.push(r);
        }
        out.sources.push(item);
    }
    if !rows_to_save.is_empty() {
        let _ = st
            .db
            .run_blocking(move |db| db.upsert_resolved_links(&rows_to_save))
            .await;
    }
}

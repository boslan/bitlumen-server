#![forbid(unsafe_code)]

mod flavour;
mod handlers;
mod hit_meta;
mod sources;
mod torznab_xml;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use serde::Serialize;

use crate::config::AppConfig;
use crate::db::{BitlumenDb, BitlumenSettings};
use crate::net_guard::{NetGuard, OriginKey};

use self::flavour::{
    build_flavour_search_url, extract_infohash, normalize_indexer_base, parse_flavour_response,
    probe_order_for_url, FlavourQuery, IndexerFlavour,
};

pub(crate) use self::flavour::{SearchKind, SearchReleaseHit};
pub(crate) use self::hit_meta::extract_magnet_dn;
pub(crate) use handlers::{handle_api_sources_get, handle_api_sources_post};

const MAX_FLAVOUR_CACHE_ENTRIES: usize = 64;
const PROBE_TIMEOUT: Duration = Duration::from_millis(3500);
const SEARCH_FANOUT_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_SEARCH_RESULTS: usize = 200;

pub(crate) struct SearchEnv<'a> {
    pub(crate) cfg: &'a AppConfig,
    pub(crate) db: &'a BitlumenDb,
    pub(crate) net: &'a NetGuard,
}

#[derive(Clone, Default)]
pub(crate) struct SearchService {
    flavour_cache: Arc<Mutex<HashMap<String, IndexerFlavour>>>,
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedSource {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) url: String,
    pub(crate) api_key: Option<String>,
    pub(crate) enabled: bool,
    pub(crate) origin: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PublicSourceView {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) kind: String,
    pub(super) url: String,
    pub(super) enabled: bool,
    pub(super) origin: String,
    pub(super) has_key: bool,
}

pub(crate) struct SearchQuery<'a> {
    pub(crate) query: &'a str,
    pub(crate) source_filter: Option<&'a str>,
    pub(crate) kind: SearchKind,
}

struct SourceQueryCtx<'a> {
    net: &'a NetGuard,
    src: &'a ResolvedSource,
    query: &'a str,
    kind: SearchKind,
    allowed_origins: &'a [OriginKey],
}

impl SearchService {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn clear_flavour_cache(&self) {
        if let Ok(mut guard) = self.flavour_cache.lock() {
            guard.clear();
        }
    }

    fn cached_flavour(&self, cache_key: &str) -> Option<IndexerFlavour> {
        self.flavour_cache
            .lock()
            .ok()
            .and_then(|g| g.get(cache_key).copied())
    }

    fn remember_flavour(&self, cache_key: String, flavour: IndexerFlavour) {
        if let Ok(mut guard) = self.flavour_cache.lock() {
            if guard.len() >= MAX_FLAVOUR_CACHE_ENTRIES && !guard.contains_key(&cache_key) {
                if let Some(first_key) = guard.keys().next().cloned() {
                    guard.remove(&first_key);
                }
            }
            guard.insert(cache_key, flavour);
        }
    }

    pub(crate) async fn search_with_kind(
        &self,
        env: &SearchEnv<'_>,
        req: &SearchQuery<'_>,
    ) -> Vec<SearchReleaseHit> {
        let trimmed = req.query.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let settings = env.db.cached_settings();
        let all_sources = resolve_all_sources(env.cfg, &settings);
        let allowed_origins = allowed_local_origins(&all_sources);
        let active: Vec<ResolvedSource> = all_sources
            .into_iter()
            .filter(|s| {
                s.enabled
                    && req
                        .source_filter
                        .map(|f| f.trim().is_empty() || s.id.eq_ignore_ascii_case(f.trim()))
                        .unwrap_or(true)
            })
            .collect();

        if active.is_empty() {
            return Vec::new();
        }

        let mut join_set = tokio::task::JoinSet::new();
        for src in active {
            let service = self.clone();
            let net = env.net.clone();
            let q = trimmed.to_string();
            let kind = req.kind;
            let origins = allowed_origins.clone();
            join_set.spawn(async move {
                let ctx = SourceQueryCtx {
                    net: &net,
                    src: &src,
                    query: &q,
                    kind,
                    allowed_origins: &origins,
                };
                service.query_one_source(&ctx).await
            });
        }

        let mut collected = Vec::new();
        let deadline = tokio::time::sleep(SEARCH_FANOUT_TIMEOUT);
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                _ = &mut deadline => {
                    join_set.abort_all();
                    break;
                }
                next = join_set.join_next() => {
                    match next {
                        Some(Ok(hits)) => collected.extend(hits),
                        Some(Err(_)) => {}
                        None => break,
                    }
                }
            }
        }

        dedupe_and_sort_hits(collected)
    }

    async fn query_one_source(&self, ctx: &SourceQueryCtx<'_>) -> Vec<SearchReleaseHit> {
        let base = normalize_indexer_base(&ctx.src.url);
        if base.is_empty() {
            return Vec::new();
        }
        let cache_key = format!("{}|{}", base, ctx.src.kind.to_ascii_lowercase());
        let search_url = |flavour| {
            build_flavour_search_url(&FlavourQuery {
                flavour,
                base: &ctx.src.url,
                query: ctx.query,
                api_key: ctx.src.api_key.as_deref(),
                kind: ctx.kind,
            })
        };

        if let Some(flavour) = self.cached_flavour(&cache_key) {
            let url = search_url(flavour);
            match ctx
                .net
                .fetch_indexer_response(&url, SEARCH_FANOUT_TIMEOUT, ctx.allowed_origins)
                .await
            {
                Ok((status, body)) if status.is_success() => {
                    if let Some(hits) = parse_flavour_response(flavour, &body) {
                        return hits;
                    }
                    // Flavour changed or upstream started returning another format; clear and re-probe.
                    if let Ok(mut g) = self.flavour_cache.lock() {
                        g.remove(&cache_key);
                    }
                }
                Ok((StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN, _)) => {
                    return Vec::new();
                }
                _ => {}
            }
        }

        let order = probe_order_for_url(&ctx.src.url, Some(&ctx.src.kind));
        for flavour in order {
            let url = search_url(flavour);
            match ctx
                .net
                .fetch_indexer_response(&url, PROBE_TIMEOUT, ctx.allowed_origins)
                .await
            {
                Ok((StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN, _)) => {
                    return Vec::new();
                }
                Ok((status, body)) if status.is_success() => {
                    if let Some(hits) = parse_flavour_response(flavour, &body) {
                        self.remember_flavour(cache_key, flavour);
                        return hits;
                    }
                }
                _ => {}
            }
        }

        Vec::new()
    }
}

fn non_empty_trimmed(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub(crate) fn resolve_all_sources(
    cfg: &AppConfig,
    settings: &BitlumenSettings,
) -> Vec<ResolvedSource> {
    let disabled: HashSet<&str> = settings
        .disabled_source_ids
        .iter()
        .map(String::as_str)
        .collect();
    let mut out = Vec::new();

    if let Some(url) = non_empty_trimmed(cfg.indexer_url.as_deref()) {
        out.push(ResolvedSource {
            id: "env".to_string(),
            name: "Default Indexer".to_string(),
            kind: "auto".to_string(),
            url,
            api_key: non_empty_trimmed(cfg.indexer_key.as_deref()),
            enabled: !disabled.contains("env"),
            origin: "env".to_string(),
        });
    }

    for (id, name, kind, url, key) in [
        (
            "jackett",
            "Jackett",
            "jackett",
            settings.jackett_url.as_str(),
            settings.jackett_key.as_str(),
        ),
        (
            "prowlarr",
            "Prowlarr",
            "prowlarr",
            settings.prowlarr_url.as_str(),
            settings.prowlarr_key.as_str(),
        ),
    ] {
        if let Some(clean_url) = non_empty_trimmed(Some(url)) {
            out.push(ResolvedSource {
                id: id.to_string(),
                name: name.to_string(),
                kind: kind.to_string(),
                url: clean_url,
                api_key: non_empty_trimmed(Some(key)),
                enabled: !disabled.contains(id),
                origin: "owner".to_string(),
            });
        }
    }

    for cs in &settings.custom_sources {
        if cs.url.trim().is_empty() {
            continue;
        }
        out.push(ResolvedSource {
            id: cs.id.clone(),
            name: cs.name.clone(),
            kind: non_empty_trimmed(Some(&cs.kind)).unwrap_or_else(|| "auto".to_string()),
            url: cs.url.clone(),
            api_key: non_empty_trimmed(cs.api_key.as_deref()),
            enabled: cs.enabled && !disabled.contains(cs.id.as_str()),
            origin: cs.origin.clone(),
        });
    }

    out
}

pub(crate) fn allowed_local_origins(sources: &[ResolvedSource]) -> Vec<OriginKey> {
    let mut out = Vec::new();
    for src in sources {
        if let Some(key) = OriginKey::parse_str(&src.url) {
            if !out.contains(&key) {
                out.push(key);
            }
        }
    }
    out
}

pub(super) fn public_source_views(
    cfg: &AppConfig,
    settings: &BitlumenSettings,
) -> Vec<PublicSourceView> {
    resolve_all_sources(cfg, settings)
        .into_iter()
        .map(|s| PublicSourceView {
            id: s.id,
            name: s.name,
            kind: s.kind,
            url: s.url,
            enabled: s.enabled,
            origin: s.origin,
            has_key: s.api_key.is_some(),
        })
        .collect()
}

fn merge_hit_fields(dst: &mut SearchReleaseHit, src: &SearchReleaseHit) {
    if dst.magnet.is_none() {
        dst.magnet = src.magnet.clone();
    }
    if dst.link.is_none() {
        dst.link = src.link.clone();
    }
    if dst.tracker.is_none() {
        dst.tracker = src.tracker.clone();
    }
    if dst.size_bytes == 0 && src.size_bytes > 0 {
        dst.size_bytes = src.size_bytes;
    }
    if dst.quality.is_none() {
        dst.quality = src.quality;
    }
    if dst.dynamic_range.is_none() {
        dst.dynamic_range = src.dynamic_range.clone();
    }
    if dst.voices.is_none() {
        dst.voices = src.voices.clone();
    }
    for &cat in &src.categories {
        if !dst.categories.contains(&cat) {
            dst.categories.push(cat);
        }
    }
}

pub(crate) fn dedupe_and_sort_hits(hits: Vec<SearchReleaseHit>) -> Vec<SearchReleaseHit> {
    let mut by_hash: HashMap<String, SearchReleaseHit> = HashMap::new();
    let mut without_hash: Vec<SearchReleaseHit> = Vec::new();

    for mut hit in hits {
        if hit.hash.is_none() {
            hit.hash = hit
                .magnet
                .as_deref()
                .and_then(extract_infohash)
                .or_else(|| hit.link.as_deref().and_then(extract_infohash));
        }
        if let Some(ref h) = hit.hash {
            let key = h.to_ascii_lowercase();
            hit.hash = Some(key.clone());
            match by_hash.get_mut(&key) {
                Some(existing) => {
                    let better_seed = hit.seeders > existing.seeders;
                    let gains_magnet = existing.magnet.is_none() && hit.magnet.is_some();
                    if better_seed || gains_magnet {
                        merge_hit_fields(&mut hit, existing);
                        *existing = hit;
                    } else {
                        merge_hit_fields(existing, &hit);
                    }
                }
                None => {
                    by_hash.insert(key, hit);
                }
            }
        } else {
            without_hash.push(hit);
        }
    }

    let mut out: Vec<SearchReleaseHit> = by_hash.into_values().chain(without_hash).collect();
    out.sort_by(|a, b| {
        b.seeders
            .cmp(&a.seeders)
            .then_with(|| b.size_bytes.cmp(&a.size_bytes))
            .then_with(|| a.title.cmp(&b.title))
    });
    out.truncate(MAX_SEARCH_RESULTS);
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn dedupes_by_lowercase_infohash_preferring_higher_seeders_and_magnet() {
        let hits = vec![
            SearchReleaseHit {
                title: "A".into(),
                magnet: None,
                link: Some("https://a/1.torrent".into()),
                hash: Some("ABCDEF0123456789ABCDEF0123456789ABCDEF01".into()),
                size_bytes: 1000,
                seeders: 5,
                peers: 1,
                tracker: Some("T1".into()),
                quality: Some(1080),
                dynamic_range: Some("HDR10".into()),
                voices: None,
                categories: Vec::new(),
            },
            SearchReleaseHit {
                title: "A".into(),
                magnet: Some("magnet:?xt=urn:btih:abcdef0123456789abcdef0123456789abcdef01".into()),
                link: None,
                hash: None,
                size_bytes: 1000,
                seeders: 25,
                peers: 3,
                tracker: Some("T2".into()),
                quality: None,
                dynamic_range: None,
                voices: Some(vec!["MVO".into()]),
                categories: Vec::new(),
            },
        ];
        let out = dedupe_and_sort_hits(hits);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].seeders, 25);
        assert!(out[0].magnet.is_some());
        assert_eq!(out[0].link.as_deref(), Some("https://a/1.torrent"));
        assert_eq!(out[0].quality, Some(1080));
        assert_eq!(out[0].dynamic_range.as_deref(), Some("HDR10"));
        assert_eq!(out[0].voices.as_deref(), Some(&["MVO".to_string()][..]));
        assert_eq!(
            out[0].hash.as_deref(),
            Some("abcdef0123456789abcdef0123456789abcdef01")
        );
    }
}

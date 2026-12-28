#![forbid(unsafe_code)]

use std::collections::HashMap;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use platform_media::play_mode::{direct_plays, DirectPlayOpts};
use source_protocol::sign::SIGNED_LIFE_SEC;
use source_protocol::wire::{ResolveResponse, SourceItem};

use crate::auth::normalize_info_hash;
use crate::error::ApiError;
use crate::mux::{IsTls, PeerAddr};
use crate::types::{FileIndex, TorrentFileStat};

use super::enrich::apply_cached_probe;
use super::episode_pick::{ext_of, parse_episode_spec, pick_torrent_file};
use super::match_kept::{
    format_rfc3339_utc, kept_matches_query, parse_resolve_params, probe_to_playback_info,
    signed_hls_url, source_from_kept, ResolveParams, SignedUrlCtx,
};
use super::media::{find_sidecar_subtitles, signed_stream_url};
use super::resolve_indexer::{append_indexer_sources, IndexerCollect};
use super::{now_ms, request_base_url, require_v1_device, V1RouteState};

const MAX_V1_SOURCES: usize = 30;

#[derive(Clone, Copy)]
struct ReadyProbeCtx<'a> {
    hash: &'a str,
    url_spec: &'a str,
    files: &'a [TorrentFileStat],
    chosen: &'a TorrentFileStat,
    probe: &'a crate::decoder::ffprobe::MediaProbeResult,
}

fn build_ready_source_from_probe(
    item: &mut SourceItem,
    params: &ResolveParams,
    sign_ctx: &SignedUrlCtx<'_>,
    ctx: ReadyProbeCtx<'_>,
) {
    apply_cached_probe(item, ctx.probe);
    let playback = probe_to_playback_info(ctx.probe, &ctx.chosen.path);
    let wants_direct = params.has_decoder
        && direct_plays(
            &playback,
            Some(&params.decoder),
            params.lang.as_deref(),
            DirectPlayOpts {
                multi_audio_hls: true,
            },
        );
    if wants_direct {
        let ext = ext_of(&ctx.chosen.path);
        item.url = Some(signed_stream_url(sign_ctx, ctx.hash, ctx.url_spec));
        item.protocol = Some(if ext == "webm" { "webm" } else { "mp4" }.to_string());
        item.single_rendition = None;
    } else {
        item.url = Some(signed_hls_url(sign_ctx, ctx.hash, ctx.url_spec));
        item.protocol = Some("hls".to_string());
        item.single_rendition = Some(true);
    }
    item.variable_ingest = Some(true);
    item.pending = None;
    let sidecars =
        find_sidecar_subtitles(ctx.files, ctx.chosen, sign_ctx, (ctx.hash, ctx.url_spec));
    if !sidecars.is_empty() {
        item.subtitles = Some(sidecars);
    }
}

async fn load_cached_or_live_files(st: &V1RouteState, hash: &str) -> Vec<TorrentFileStat> {
    let h_stats = hash.to_string();
    let files: Vec<TorrentFileStat> = st
        .db
        .run_blocking(move |db| db.load_info_cache_stats(&h_stats))
        .await
        .ok()
        .flatten()
        .and_then(|j| serde_json::from_str(&j).ok())
        .unwrap_or_default();
    if files.is_empty() {
        st.engine
            .get(hash, 0, None)
            .await
            .map(|s| s.file_stats)
            .unwrap_or_default()
    } else {
        files
    }
}

async fn resolve_by_source_id(
    st: &V1RouteState,
    target: (&str, &str),
    params: &ResolveParams,
    sign_ctx: &SignedUrlCtx<'_>,
) -> Option<SourceItem> {
    let (source_id, expires_at) = target;
    let sid = source_id.to_string();
    let row = st
        .db
        .run_blocking(move |db| db.get_resolved_link(&sid))
        .await
        .ok()
        .flatten();
    let (hash, file_spec, label, size, quality, seeders, peers, tracker, voices, dr) = match row {
        Some(r) => (
            r.hash,
            r.file_spec,
            r.title,
            u64::try_from(r.size_bytes.max(0)).unwrap_or(0),
            r.quality.and_then(|q| u32::try_from(q).ok()),
            Some(u64::try_from(r.seeders.max(0)).unwrap_or(0)),
            Some(u64::try_from(r.peers.max(0)).unwrap_or(0)),
            r.tracker,
            r.voices_json
                .and_then(|j| serde_json::from_str::<Vec<String>>(&j).ok()),
            r.dynamic_range,
        ),
        None => {
            let (h, spec) = source_id.split_once(':')?;
            let h_norm = normalize_info_hash(h)?;
            (
                h_norm,
                spec.to_string(),
                String::new(),
                0,
                None,
                None,
                None,
                None,
                None,
                None,
            )
        }
    };
    let files = load_cached_or_live_files(st, &hash).await;
    let mut item = SourceItem {
        id: Some(source_id.to_string()),
        url: None,
        pending: Some(true),
        variable_ingest: Some(true),
        protocol: Some("hls".to_string()),
        quality,
        label: (!label.is_empty()).then_some(label),
        size: (size > 0).then_some(size),
        expires_at: Some(expires_at.to_string()),
        seeders,
        peers,
        tracker,
        voices,
        dynamic_range: dr,
        ..SourceItem::default()
    };
    let ep_query = parse_episode_spec(&file_spec);
    if let Some(chosen) = pick_torrent_file(&files, &ep_query) {
        if let Some(fidx) = FileIndex::from_i64(chosen.id) {
            let url_spec = chosen.id.to_string();
            if let Some(probe) = st.decoder.prober.get_cached_async(&hash, fidx).await {
                build_ready_source_from_probe(
                    &mut item,
                    params,
                    sign_ctx,
                    ReadyProbeCtx {
                        hash: &hash,
                        url_spec: &url_spec,
                        files: &files,
                        chosen,
                        probe: &probe,
                    },
                );
            } else if st.v1.requests.is_source_playable(source_id) {
                item.url = Some(signed_hls_url(sign_ctx, &hash, &url_spec));
                item.pending = None;
                item.single_rendition = Some(true);
            }
        }
    }
    Some(item)
}

async fn collect_kept_sources(
    st: &V1RouteState,
    params: &ResolveParams,
    sign_ctx: &SignedUrlCtx<'_>,
    expires_at: &str,
) -> (HashMap<String, usize>, Vec<SourceItem>) {
    let kept = st.torrents.list_statuses().await.unwrap_or_default();
    let mut seen_hashes = HashMap::new();
    let mut sources = Vec::new();
    for entry in &kept {
        if sources.len() >= MAX_V1_SOURCES {
            break;
        }
        if !kept_matches_query(entry, params) {
            continue;
        }
        let Some(mut item) = source_from_kept(entry, params, sign_ctx, expires_at) else {
            continue;
        };
        if let Some(hash) = normalize_info_hash(&entry.hash) {
            let chosen = pick_torrent_file(&entry.file_stats, &params.episode_query());
            let file_index = chosen
                .and_then(|f| FileIndex::from_i64(f.id))
                .unwrap_or(FileIndex::FIRST);
            if let Some(probe) = st.decoder.prober.get_cached_async(&hash, file_index).await {
                if let Some(chosen_file) = chosen {
                    let url_spec = chosen_file.id.to_string();
                    build_ready_source_from_probe(
                        &mut item,
                        params,
                        sign_ctx,
                        ReadyProbeCtx {
                            hash: &hash,
                            url_spec: &url_spec,
                            files: &entry.file_stats,
                            chosen: chosen_file,
                            probe: &probe,
                        },
                    );
                } else {
                    apply_cached_probe(&mut item, &probe);
                }
            }
            seen_hashes.insert(hash, sources.len());
        }
        sources.push(item);
    }
    (seen_hashes, sources)
}

fn not_found_resolve(reason: &'static str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(ResolveResponse {
            available: false,
            reason: Some(reason.to_string()),
            ..ResolveResponse::default()
        }),
    )
        .into_response()
}

pub(crate) async fn handle_v1_resolve(
    State(st): State<V1RouteState>,
    parts: axum::http::request::Parts,
) -> Response {
    let peer = parts.extensions.get::<PeerAddr>().copied();
    if let Err(resp) = require_v1_device(&st, &parts.headers, peer).await {
        return *resp;
    }
    let params = parse_resolve_params(&parts.uri);
    if params.tmdb_id.is_none() {
        return ApiError::bad_field("tmdb_id").into_response();
    }
    let exp = now_ms() / 1000 + SIGNED_LIFE_SEC;
    let expires_at = format_rfc3339_utc(exp);
    let is_tls = parts.extensions.get::<IsTls>().is_some_and(|v| v.0);
    let base = request_base_url(&parts.headers, &parts.uri, is_tls, st.local_port);
    let sign_ctx = SignedUrlCtx {
        base: &base,
        secret: &st.v1.stream_secret,
        exp,
    };

    if let Some(source_id) = params.source_id.as_deref() {
        let Some(item) =
            resolve_by_source_id(&st, (source_id, &expires_at), &params, &sign_ctx).await
        else {
            return not_found_resolve("not_found");
        };
        return Json(ResolveResponse {
            available: true,
            title: params.titles.into_iter().next(),
            sources: Some(vec![item]),
            ..ResolveResponse::default()
        })
        .into_response();
    }

    let (mut seen_hashes, mut sources) =
        collect_kept_sources(&st, &params, &sign_ctx, &expires_at).await;
    if sources.len() < MAX_V1_SOURCES {
        append_indexer_sources(
            &st,
            &params,
            IndexerCollect {
                seen_hashes: &mut seen_hashes,
                sources: &mut sources,
            },
        )
        .await;
    }
    if sources.is_empty() {
        let reason = if params.held_back {
            "not_out"
        } else {
            "not_found"
        };
        return not_found_resolve(reason);
    }

    Json(ResolveResponse {
        available: true,
        title: params.titles.into_iter().next(),
        sources: Some(sources),
        ..ResolveResponse::default()
    })
    .into_response()
}

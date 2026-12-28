#![forbid(unsafe_code)]

use axum::http::Uri;
use platform_media::play_mode::{AudioTrackInfo, DecoderProfile, MediaPlaybackInfo};
use serde_json::Value;
use source_protocol::sign::sign_url;
use source_protocol::wire::SourceItem;

use crate::auth::normalize_info_hash;
use crate::decoder::ffprobe::MediaProbeResult;
use crate::http_torrents::TorrentStatusDto;

use super::episode_pick::{ext_of, format_episode_spec, pick_torrent_file, EpisodeQuery};

#[derive(Default)]
pub(super) struct ResolveParams {
    pub(super) tmdb_id: Option<u64>,
    pub(super) source_id: Option<String>,
    pub(super) lang: Option<String>,
    pub(super) media_type: String,
    pub(super) season: Option<u32>,
    pub(super) episode: Option<u32>,
    pub(super) absolute_episode: Option<u32>,
    pub(super) episode_titles: Vec<String>,
    pub(super) titles: Vec<String>,
    pub(super) year: Option<u32>,
    pub(super) held_back: bool,
    pub(super) decoder: DecoderProfile,
    pub(super) has_decoder: bool,
}

impl ResolveParams {
    pub(super) fn episode_query(&self) -> EpisodeQuery {
        EpisodeQuery {
            season: self.season,
            episode: self.episode,
            absolute_episode: self.absolute_episode,
            episode_titles: self.episode_titles.clone(),
        }
    }
}

pub(super) struct SignedUrlCtx<'a> {
    pub(super) base: &'a str,
    pub(super) secret: &'a [u8],
    pub(super) exp: i64,
}

pub(super) fn format_rfc3339_utc(unix_sec: i64) -> String {
    let sec = unix_sec.max(0);
    let days = sec.div_euclid(86_400);
    let sod = sec.rem_euclid(86_400);
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;
    // Howard Hinnant's civil-from-days conversion (epoch = 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = if m <= 2 { y + 1 } else { y };
    format!("{yr:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn parse_csv_lower(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

pub(super) fn probe_to_playback_info(
    probe: &MediaProbeResult,
    file_path: &str,
) -> MediaPlaybackInfo {
    let container = ext_of(file_path);
    let video_codec = probe
        .tracks
        .iter()
        .find(|t| t.kind == "video")
        .and_then(|t| {
            t.codec
                .as_deref()
                .or_else(|| t.caps_name.strip_prefix("video/x-"))
                .map(|c| match c.to_ascii_lowercase().as_str() {
                    "h265" | "hevc" => "hevc".to_string(),
                    "avc" | "h264" => "h264".to_string(),
                    other => other.to_string(),
                })
        });
    let audio = probe
        .tracks
        .iter()
        .filter(|t| t.kind == "audio")
        .map(|t| AudioTrackInfo {
            codec: t
                .codec
                .as_deref()
                .or_else(|| t.caps_name.strip_prefix("audio/x-"))
                .unwrap_or("")
                .to_ascii_lowercase(),
            lang: t.language.clone(),
            channels: t.channels.and_then(|c| u32::try_from(c).ok()),
            default: t.is_default == Some(true),
        })
        .collect();
    MediaPlaybackInfo {
        container,
        video_codec,
        audio,
    }
}

pub(super) fn parse_resolve_params(uri: &Uri) -> ResolveParams {
    let mut out = ResolveParams {
        media_type: "movie".to_string(),
        ..Default::default()
    };
    let mut main_title = String::new();
    let mut orig_title = String::new();
    let mut aliases = Vec::new();
    for (k, v) in url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()) {
        let val = v.trim();
        match k.as_ref() {
            "tmdb_id" => out.tmdb_id = val.parse::<u64>().ok().filter(|&n| n > 0),
            "source_id" if !val.is_empty() => out.source_id = Some(val.to_string()),
            "lang" if !val.is_empty() => out.lang = Some(val.to_ascii_lowercase()),
            "decoder_video" if !val.is_empty() => {
                out.decoder.video = parse_csv_lower(val);
                out.has_decoder = true;
            }
            "decoder_audio" if !val.is_empty() => {
                out.decoder.audio = parse_csv_lower(val);
                out.has_decoder = true;
            }
            "decoder_direct" if !val.is_empty() => {
                out.decoder.direct = parse_csv_lower(val);
                out.has_decoder = true;
            }
            "decoder_no_direct_audio_switch" if val == "1" || val == "true" => {
                out.decoder.no_direct_audio_switch = true;
            }
            "held_back" if val == "1" || val.eq_ignore_ascii_case("true") => {
                out.held_back = true;
            }
            "type" if val == "tv" || val == "movie" => out.media_type = val.to_string(),
            "season" => out.season = val.parse::<u32>().ok().filter(|&n| n > 0),
            "episode" => out.episode = val.parse::<u32>().ok().filter(|&n| n > 0),
            "absolute_episode" => out.absolute_episode = val.parse::<u32>().ok().filter(|&n| n > 0),
            "episode_title" if !val.is_empty() => out.episode_titles.push(val.to_string()),
            "year" => {
                out.year = val
                    .parse::<u32>()
                    .ok()
                    .filter(|&y| (1880..=2100).contains(&y));
            }
            "title" if !val.is_empty() => main_title = val.to_string(),
            "original_title" if !val.is_empty() => orig_title = val.to_string(),
            "alias" if !val.is_empty() => aliases.push(val.to_string()),
            _ => {}
        }
    }
    for cand in [orig_title, main_title].into_iter().chain(aliases) {
        if !cand.is_empty() && !out.titles.iter().any(|t| t.eq_ignore_ascii_case(&cand)) {
            out.titles.push(cand);
        }
    }
    out
}

fn clean_words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

pub(super) fn title_matches(haystack: &str, candidates: &[String], year: Option<u32>) -> bool {
    let hay_words = clean_words(haystack);
    if hay_words.is_empty() {
        return false;
    }
    for cand in candidates {
        let need = clean_words(cand);
        if need.is_empty() {
            continue;
        }
        if need.iter().all(|w| hay_words.contains(w)) {
            if let Some(y) = year {
                let y_str = y.to_string();
                let has_other_year = hay_words.iter().any(|w| {
                    w.len() == 4
                        && w.chars().all(|c| c.is_ascii_digit())
                        && w.parse::<u32>()
                            .is_ok_and(|n| (1900..=2100).contains(&n) && n != y)
                });
                if has_other_year && !hay_words.contains(&y_str) {
                    continue;
                }
            }
            return true;
        }
    }
    false
}

pub(super) fn kept_matches_query(entry: &TorrentStatusDto, params: &ResolveParams) -> bool {
    if let Some(want_id) = params.tmdb_id {
        if let Some(data) = entry.data.as_deref() {
            if let Ok(val) = serde_json::from_str::<Value>(data) {
                let entry_id = val
                    .get("tmdbId")
                    .or_else(|| val.get("tmdb_id"))
                    .or_else(|| val.get("id"))
                    .and_then(Value::as_u64);
                if entry_id == Some(want_id) {
                    return true;
                }
            }
        }
    }
    title_matches(&entry.title, &params.titles, params.year)
        || title_matches(&entry.name, &params.titles, params.year)
}

pub(super) fn infer_quality(text: &str) -> Option<u32> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("2160")
        || contains_ascii_token(&lower, "4k")
        || contains_ascii_token(&lower, "uhd")
    {
        Some(2160)
    } else if lower.contains("1440") {
        Some(1440)
    } else if lower.contains("1080p")
        || lower.contains("1080i")
        || contains_ascii_token(&lower, "1080")
        || contains_ascii_token(&lower, "fhd")
        || lower.contains("fullhd")
    {
        Some(1080)
    } else if lower.contains("720p")
        || lower.contains("720i")
        || contains_ascii_token(&lower, "720")
        || lower.contains("hdrip")
    {
        Some(720)
    } else if lower.contains("480p")
        || contains_ascii_token(&lower, "480")
        || lower.contains("dvdrip")
    {
        Some(480)
    } else {
        None
    }
}

pub(super) fn infer_video_codec(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("hevc")
        || lower.contains("x265")
        || lower.contains("h265")
        || lower.contains("h.265")
    {
        Some("hevc".to_string())
    } else if lower.contains("av1") {
        Some("av1".to_string())
    } else if lower.contains("x264")
        || lower.contains("h264")
        || lower.contains("h.264")
        || lower.contains("avc")
    {
        Some("h264".to_string())
    } else {
        None
    }
}

fn contains_ascii_token(haystack: &str, token: &str) -> bool {
    let bytes = haystack.as_bytes();
    haystack.match_indices(token).any(|(start, _)| {
        let left_ok = start == 0 || !bytes.get(start - 1).is_some_and(u8::is_ascii_alphanumeric);
        let end = start + token.len();
        let right_ok = !bytes.get(end).is_some_and(u8::is_ascii_alphanumeric);
        left_ok && right_ok
    })
}

pub(super) fn infer_dynamic_range(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("dolby vision")
        || lower.contains("dolby.vision")
        || lower.contains("dovi")
        || contains_ascii_token(&lower, "dv")
    {
        Some("DV".to_string())
    } else if lower.contains("hlg") {
        Some("HLG".to_string())
    } else if lower.contains("hdr10") || contains_ascii_token(&lower, "hdr") {
        Some("HDR10".to_string())
    } else if lower.contains("10bit") || lower.contains("10-bit") {
        Some("10-bit".to_string())
    } else if contains_ascii_token(&lower, "sdr") {
        Some("SDR".to_string())
    } else {
        None
    }
}

pub(super) fn signed_hls_url(ctx: &SignedUrlCtx<'_>, hash: &str, file_spec: &str) -> String {
    let sign_id = format!("v1hls:{hash}:{file_spec}");
    let sig = sign_url(ctx.secret, &sign_id, ctx.exp);
    format!(
        "{}/api/v1/hls/{hash}/{file_spec}/master.m3u8?exp={}&sig={sig}",
        ctx.base, ctx.exp
    )
}

pub(super) fn source_from_kept(
    entry: &TorrentStatusDto,
    params: &ResolveParams,
    ctx: &SignedUrlCtx<'_>,
    expires_at: &str,
) -> Option<SourceItem> {
    let hash = normalize_info_hash(&entry.hash)?;
    let ep_query = params.episode_query();
    let chosen = pick_torrent_file(&entry.file_stats, &ep_query);
    if params.season.is_some()
        && params.episode.is_some()
        && !entry.file_stats.is_empty()
        && chosen.is_none()
    {
        return None;
    }
    let canonical_spec =
        format_episode_spec(params.season, params.episode, params.absolute_episode);
    let url_spec = chosen.map_or_else(|| canonical_spec.clone(), |f| f.id.to_string());
    let path_str = chosen.map(|f| f.path.as_str()).unwrap_or(&entry.name);
    let combined = format!("{} {path_str}", entry.title);
    let size = chosen
        .and_then(|f| u64::try_from(f.length).ok())
        .filter(|&s| s > 0)
        .or_else(|| u64::try_from(entry.torrent_size).ok())
        .unwrap_or(0);
    let container = {
        let ext = ext_of(path_str);
        if ext.is_empty() {
            "mkv".to_string()
        } else {
            ext
        }
    };
    let seeders = u64::try_from(entry.connected_seeders)
        .ok()
        .filter(|&n| n > 0);
    let peers = u64::try_from(entry.total_peers).ok().filter(|&n| n > 0);
    let dr = infer_dynamic_range(&combined);
    Some(SourceItem {
        id: Some(format!("{hash}:{canonical_spec}")),
        url: Some(signed_hls_url(ctx, &hash, &url_spec)),
        protocol: Some("hls".to_string()),
        quality: infer_quality(&combined),
        label: Some(if entry.title.trim().is_empty() {
            entry.name.clone()
        } else {
            entry.title.clone()
        }),
        size: Some(size),
        container: Some(container),
        video_codec: infer_video_codec(&combined),
        expires_at: Some(expires_at.to_string()),
        seeders,
        peers,
        dynamic_range: dr,
        variable_ingest: Some(true),
        single_rendition: Some(true),
        ..SourceItem::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infer_quality_and_dynamic_range_handle_bracketed_and_1440_tokens() {
        assert_eq!(infer_quality("Movie.2160.WEB-DL"), Some(2160));
        assert_eq!(infer_quality("Movie 1440p WEB-DL"), Some(1440));
        assert_eq!(infer_quality("Movie 1080i HDTV"), Some(1080));
        assert_eq!(infer_quality("Movie [1080] WEB-DL"), Some(1080));
        assert_eq!(infer_quality("Movie DVDRip"), Some(480));
        assert_eq!(infer_quality("Movie 10800"), None);
        assert_eq!(infer_dynamic_range("Movie 2160p [DV]"), Some("DV".into()));
        assert_eq!(infer_dynamic_range("Movie (DV) HDR10"), Some("DV".into()));
        assert_eq!(
            infer_dynamic_range("Movie 10bit x265"),
            Some("10-bit".into())
        );
        assert_eq!(infer_dynamic_range("Movie [SDR]"), Some("SDR".into()));
    }

    #[test]
    fn source_from_kept_carries_seeders_and_peers_when_positive() {
        let entry = TorrentStatusDto {
            hash: "0123456789abcdef0123456789abcdef01234567".to_string(),
            title: "Movie (2024) 2160p [DV]".to_string(),
            name: "Movie.2024.mkv".to_string(),
            torrent_size: 4_000_000_000,
            timestamp: 0,
            stat: 0,
            stat_string: String::new(),
            loaded_size: 0,
            preloaded_bytes: 0,
            download_speed: 0.0,
            upload_speed: 0.0,
            total_peers: 12,
            active_peers: 4,
            connected_seeders: 7,
            active_readers: None,
            file_stats: Vec::new(),
            poster: None,
            category: None,
            data: None,
        };
        let params = ResolveParams::default();
        let sign_ctx = SignedUrlCtx {
            base: "https://bitlumen.local",
            secret: b"secret",
            exp: 1_900_000_000,
        };
        let item = source_from_kept(&entry, &params, &sign_ctx, "2026-11-26T00:00:00Z");
        assert!(item.is_some());
        if let Some(src) = item {
            assert_eq!(src.seeders, Some(7));
            assert_eq!(src.peers, Some(12));
            assert_eq!(src.dynamic_range.as_deref(), Some("DV"));
        }
    }

    #[test]
    fn source_from_kept_rejects_unmatched_tv_pack_and_picks_distinct_episodes() {
        use crate::types::TorrentFileStat;

        let f = |id: i64, path: &str, length: i64| TorrentFileStat {
            id,
            path: path.into(),
            length,
        };
        let entry = TorrentStatusDto {
            hash: "53d83b465a76c8295fa5f8780d9d74ce2398111e".to_string(),
            title: "Виза невесты (1-8 сезоны) 1080p".to_string(),
            name: "90 Day Fiance".to_string(),
            torrent_size: 478_341_245_174,
            timestamp: 0,
            stat: 0,
            stat_string: String::new(),
            loaded_size: 0,
            preloaded_bytes: 0,
            download_speed: 0.0,
            upload_speed: 0.0,
            total_peers: 1,
            active_peers: 1,
            connected_seeders: 2,
            active_readers: None,
            file_stats: vec![
                f(40, "Сезон 4/Выпуск 01.mkv", 1_200),
                f(42, "Сезон 4/Выпуск 03.mkv", 1_200),
                f(51, "Сезон 4/Выпуск 12 Финал.mkv", 5_000),
            ],
            poster: None,
            category: None,
            data: None,
        };
        let sign_ctx = SignedUrlCtx {
            base: "https://bitlumen.local",
            secret: b"secret",
            exp: 1_900_000_000,
        };
        let uri1: Uri = "/api/v1/resolve?tmdb_id=73319&type=tv&season=4&episode=1&absolute_episode=47&episode_title=First"
            .parse()
            .unwrap();
        let uri3: Uri =
            "/api/v1/resolve?tmdb_id=73319&type=tv&season=4&episode=3&absolute_episode=49"
                .parse()
                .unwrap();
        let uri99: Uri = "/api/v1/resolve?tmdb_id=73319&type=tv&season=4&episode=99"
            .parse()
            .unwrap();

        let p1 = parse_resolve_params(&uri1);
        assert_eq!(p1.absolute_episode, Some(47));
        assert_eq!(p1.episode_titles, vec!["First".to_string()]);
        let exp_ts = "2026-11-30T00:00:00Z";
        let s1 = source_from_kept(&entry, &p1, &sign_ctx, exp_ts).unwrap();
        let s3 = source_from_kept(&entry, &parse_resolve_params(&uri3), &sign_ctx, exp_ts).unwrap();
        let h = "53d83b465a76c8295fa5f8780d9d74ce2398111e";
        assert_eq!(s1.id.as_deref(), Some(format!("{h}:s4e1a47").as_str()));
        assert!(s1
            .url
            .as_deref()
            .is_some_and(|u| u.contains(&format!("/api/v1/hls/{h}/40/master.m3u8"))));
        assert_eq!(s3.id.as_deref(), Some(format!("{h}:s4e3a49").as_str()));
        assert!(s3
            .url
            .as_deref()
            .is_some_and(|u| u.contains(&format!("/api/v1/hls/{h}/42/master.m3u8"))));
        assert!(
            source_from_kept(&entry, &parse_resolve_params(&uri99), &sign_ctx, exp_ts).is_none()
        );

        let mut cold = entry;
        cold.file_stats.clear();
        let cold_s3 =
            source_from_kept(&cold, &parse_resolve_params(&uri3), &sign_ctx, exp_ts).unwrap();
        assert_eq!(cold_s3.id.as_deref(), Some(format!("{h}:s4e3a49").as_str()));
    }
}

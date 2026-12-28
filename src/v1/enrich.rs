#![forbid(unsafe_code)]

use source_protocol::wire::SourceItem;

use crate::decoder::ffprobe::MediaProbeResult;
use crate::search::SearchReleaseHit;

use super::match_kept::{infer_dynamic_range, infer_quality, infer_video_codec};

fn is_voice_kind(title: &str) -> bool {
    let lower = title.to_lowercase();
    let trimmed = lower.trim();
    [
        "dub",
        "mvo",
        "dvo",
        "avo",
        "vo",
        "amateur",
        "original",
        "дубляж",
        "дубл",
        "многоголос",
        "двухголос",
        "одноголос",
        "авторск",
        "любительск",
        "оригинал",
    ]
    .iter()
    .any(|kw| {
        trimmed == *kw
            || trimmed.starts_with(&format!("{kw} "))
            || trimmed.starts_with(&format!("{kw},"))
            || trimmed.starts_with(&format!("{kw}("))
            || trimmed.starts_with(&format!("{kw}-"))
    })
}

fn is_language_word(title: &str) -> bool {
    let lower = title.to_lowercase();
    let trimmed = lower.trim();
    matches!(
        trimmed,
        "ru" | "rus"
            | "russian"
            | "русский"
            | "русская"
            | "en"
            | "eng"
            | "english"
            | "английский"
            | "английская"
            | "uk"
            | "ukr"
            | "ukrainian"
            | "украинский"
            | "українська"
    )
}

fn push_unique_capped(out: &mut Vec<String>, val: String) {
    if !val.is_empty() && out.len() < 16 && !out.contains(&val) {
        out.push(val);
    }
}

pub(super) fn apply_cached_probe(item: &mut SourceItem, probe: &MediaProbeResult) {
    if item.duration_sec.is_none() {
        if let Some(ns) = probe.duration_ns.filter(|&d| d > 0) {
            item.duration_sec = Some((ns as f64) / 1e9);
        }
    }
    if let Some(video) = probe.tracks.iter().find(|t| t.kind == "video") {
        if let Some(h) = video.height.filter(|&h| h > 0) {
            let q = if h >= 2160 {
                Some(2160)
            } else if h >= 1440 {
                Some(1440)
            } else if h >= 1080 {
                Some(1080)
            } else if h >= 720 {
                Some(720)
            } else if h >= 480 {
                Some(480)
            } else {
                None
            };
            if q.is_some() {
                item.quality = q;
            }
        }
        let codec = match video.caps_name.as_str() {
            "video/x-h265" => Some("hevc"),
            "video/x-h264" => Some("h264"),
            "video/x-av1" => Some("av1"),
            "video/x-vp9" => Some("vp9"),
            _ => None,
        };
        if let Some(c) = codec {
            item.video_codec = Some(c.to_string());
        }
        let dr = if video.is_dolby_vision == Some(true) {
            Some("DV")
        } else if video.transfer.as_deref() == Some("arib-std-b67") {
            Some("HLG")
        } else if video.transfer.as_deref() == Some("smpte2084")
            || video.has_mastering_display_info == Some(true)
            || video.has_content_light_level == Some(true)
        {
            Some("HDR10")
        } else if video.bit_depth.is_some_and(|b| b >= 10) {
            Some("10-bit")
        } else {
            None
        };
        if let Some(next_dr) = dr {
            if !(item.dynamic_range.as_deref() == Some("DV") && next_dr == "HDR10") {
                item.dynamic_range = Some(next_dr.to_string());
            }
        }
    }

    let mut voices = Vec::new();
    let mut sub_langs = Vec::new();
    for track in &probe.tracks {
        if track.kind == "audio" {
            let title = track.title.as_deref().map(str::trim).unwrap_or("");
            let lang = track
                .language
                .as_deref()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case("und"))
                .map(str::to_ascii_uppercase);
            let label = match lang {
                None => title.to_string(),
                Some(_) if !title.is_empty() && is_voice_kind(title) => title.to_string(),
                Some(l) if title.is_empty() || is_language_word(title) => l,
                Some(l) => format!("{l} ({title})"),
            };
            push_unique_capped(&mut voices, label);
        } else if track.kind == "subtitle" {
            if let Some(l) = track
                .language
                .as_deref()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case("und"))
            {
                push_unique_capped(&mut sub_langs, l.to_ascii_lowercase());
            }
        }
    }
    if !voices.is_empty() {
        item.voices = Some(voices);
    }
    if !sub_langs.is_empty() {
        item.subtitle_langs = Some(sub_langs);
    }
}

fn after_year(title: &str) -> &str {
    let bytes = title.as_bytes();
    for (idx, win) in bytes.windows(4).enumerate() {
        let is_year = matches!(
            win,
            [b'1', b'9', d2, d3] | [b'2', b'0', d2, d3]
                if d2.is_ascii_digit() && d3.is_ascii_digit()
        );
        if !is_year {
            continue;
        }
        let left_ok = !idx
            .checked_sub(1)
            .and_then(|i| bytes.get(i))
            .is_some_and(u8::is_ascii_digit);
        let right_ok = !bytes.get(idx + 4).is_some_and(u8::is_ascii_digit);
        if left_ok && right_ok {
            if let Some(rest) = title.get(idx + 4..) {
                return rest;
            }
        }
    }
    title
}

fn contains_unicode_token(haystack: &str, token: &str) -> bool {
    haystack.match_indices(token).any(|(start, _)| {
        let left_ok = !haystack
            .get(..start)
            .and_then(|s| s.chars().next_back())
            .is_some_and(char::is_alphanumeric);
        let end = start + token.len();
        let right_ok = !haystack
            .get(end..)
            .and_then(|s| s.chars().next())
            .is_some_and(char::is_alphanumeric);
        left_ok && right_ok
    })
}

pub(super) fn title_names_voices(title: &str) -> bool {
    let tail = after_year(title);
    let lower = tail.to_lowercase();
    const TOKENS: &[&str] = &[
        "dub",
        "mvo",
        "dvo",
        "avo",
        "original",
        "оригинал",
        "дубляж",
        "sub",
        "subs",
        "subtitles",
        "субтитры",
    ];
    const STEMS: &[&str] = &[
        "многоголос",
        "двухголос",
        "одноголос",
        "авторск",
        "любительск",
    ];
    const CYRILLIC_CODES: &[&str] = &["ПМ", "ПД", "ПО", "ДБ", "ЛМ"];
    TOKENS.iter().any(|tok| contains_unicode_token(&lower, tok))
        || STEMS.iter().any(|stem| lower.contains(stem))
        || CYRILLIC_CODES
            .iter()
            .any(|code| contains_unicode_token(tail, code))
}

fn item_has_release_meta(label: &str) -> bool {
    infer_quality(label).is_some()
        || infer_video_codec(label).is_some()
        || infer_dynamic_range(label).is_some()
        || title_names_voices(label)
}

pub(super) fn enrich_kept_from_hit(item: &mut SourceItem, hit: &SearchReleaseHit) {
    if item.size.unwrap_or(0) == 0 && hit.size_bytes > 0 {
        item.size = Some(hit.size_bytes);
    }
    if item.quality.is_none() {
        item.quality = infer_quality(&hit.title).or(hit.quality);
    }
    if item.video_codec.is_none() {
        item.video_codec = infer_video_codec(&hit.title);
    }
    if hit.seeders > 0 && item.seeders.unwrap_or(0) == 0 {
        item.seeders = Some(hit.seeders);
        item.peers = Some(hit.peers);
    }
    if item.tracker.is_none() && hit.tracker.is_some() {
        item.tracker = hit.tracker.clone();
    }
    if item.dynamic_range.is_none() {
        item.dynamic_range = infer_dynamic_range(&hit.title).or_else(|| hit.dynamic_range.clone());
    }
    let current_label = item.label.as_deref().unwrap_or("");
    if item.voices.is_none()
        && !title_names_voices(current_label)
        && !title_names_voices(&hit.title)
    {
        if let Some(ref v) = hit.voices {
            if !v.is_empty() {
                item.voices = Some(v.clone());
            }
        }
    }
    if !item_has_release_meta(current_label)
        && hit.title.len() > current_label.len()
        && item_has_release_meta(&hit.title)
    {
        item.label = Some(hit.title.clone());
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::decoder::ffprobe::MediaProbeTrack;

    #[test]
    fn apply_cached_probe_and_enrich_kept_from_hit_populate_metadata() {
        let mut src = SourceItem {
            id: Some("0123456789abcdef0123456789abcdef01234567:1".to_string()),
            url: Some("https://bitlumen.local/api/v1/hls/x/1/master.m3u8".to_string()),
            protocol: Some("hls".to_string()),
            quality: Some(1080),
            label: Some("Movie (2024) 1080p HDR10".to_string()),
            size: Some(4_000_000_000),
            container: Some("mkv".to_string()),
            expires_at: Some("2026-11-26T00:00:00Z".to_string()),
            dynamic_range: Some("HDR10".to_string()),
            ..SourceItem::default()
        };
        let probe = MediaProbeResult {
            duration_ns: Some(6_060_000_000_000),
            start_time_ns: None,
            file_size: Some(4_000_000_000),
            tracks: vec![
                MediaProbeTrack {
                    index: 0,
                    kind: "video".to_string(),
                    caps_name: "video/x-h265".to_string(),
                    height: Some(2160),
                    is_dolby_vision: Some(true),
                    ..Default::default()
                },
                MediaProbeTrack {
                    index: 0,
                    kind: "audio".to_string(),
                    title: Some("Дубляж, RHS".to_string()),
                    language: Some("rus".to_string()),
                    ..Default::default()
                },
                MediaProbeTrack {
                    index: 1,
                    kind: "audio".to_string(),
                    title: Some("Original".to_string()),
                    language: Some("eng".to_string()),
                    ..Default::default()
                },
                MediaProbeTrack {
                    index: 0,
                    kind: "subtitle".to_string(),
                    language: Some("rus".to_string()),
                    ..Default::default()
                },
                MediaProbeTrack {
                    index: 1,
                    kind: "subtitle".to_string(),
                    language: Some("eng".to_string()),
                    ..Default::default()
                },
            ],
        };
        apply_cached_probe(&mut src, &probe);
        assert_eq!(src.quality, Some(2160));
        assert_eq!(src.video_codec.as_deref(), Some("hevc"));
        assert_eq!(src.duration_sec, Some(6060.0));
        assert_eq!(src.dynamic_range.as_deref(), Some("DV"));
        assert_eq!(
            src.voices.as_deref(),
            Some(&["Дубляж, RHS".to_string(), "Original".to_string()][..])
        );
        assert_eq!(
            src.subtitle_langs.as_deref(),
            Some(&["rus".to_string(), "eng".to_string()][..])
        );

        let hit = SearchReleaseHit {
            title: "Movie".to_string(),
            magnet: None,
            link: None,
            hash: Some("0123456789abcdef0123456789abcdef01234567".to_string()),
            size_bytes: 4_000_000_000,
            seeders: 55,
            peers: 12,
            tracker: Some("rutor".to_string()),
            quality: None,
            dynamic_range: None,
            voices: None,
            categories: Vec::new(),
        };
        enrich_kept_from_hit(&mut src, &hit);
        assert_eq!(src.seeders, Some(55));
        assert_eq!(src.peers, Some(12));
        assert_eq!(src.tracker.as_deref(), Some("rutor"));
    }

    #[test]
    fn enrich_kept_from_hit_fills_missing_size_quality_codec_dr_voices_and_label() {
        assert!(title_names_voices("Увидеть всё (2026) (ПМ) [WEB-DL]"));
        assert!(title_names_voices("Movie (2026) Dub (RHS) + Original"));
        assert!(!title_names_voices("Увидеть всё"));

        let mut bare = SourceItem {
            id: Some("0123456789abcdef0123456789abcdef01234567:auto".to_string()),
            url: Some("https://bitlumen.local/api/v1/hls/x/auto/master.m3u8".to_string()),
            protocol: Some("hls".to_string()),
            label: Some("Увидеть всё".to_string()),
            size: Some(0),
            container: Some("mkv".to_string()),
            expires_at: Some("2026-11-26T00:00:00Z".to_string()),
            ..SourceItem::default()
        };
        let hit = SearchReleaseHit {
            title: "Увидеть все (2026) WEB-DL [H.265/1080p] [HDR10]".to_string(),
            magnet: None,
            link: None,
            hash: Some("0123456789abcdef0123456789abcdef01234567".to_string()),
            size_bytes: 2_319_282_339,
            seeders: 23,
            peers: 4,
            tracker: Some("nnmclub".to_string()),
            quality: Some(1080),
            dynamic_range: Some("HDR10".to_string()),
            voices: Some(vec!["MVO".to_string()]),
            categories: Vec::new(),
        };
        enrich_kept_from_hit(&mut bare, &hit);
        assert_eq!(bare.size, Some(2_319_282_339));
        assert_eq!(bare.quality, Some(1080));
        assert_eq!(bare.video_codec.as_deref(), Some("hevc"));
        assert_eq!(
            bare.label.as_deref(),
            Some("Увидеть все (2026) WEB-DL [H.265/1080p] [HDR10]")
        );
        assert_eq!(bare.dynamic_range.as_deref(), Some("HDR10"));
        assert_eq!(bare.voices.as_deref(), Some(&["MVO".to_string()][..]));
        assert_eq!(bare.seeders, Some(23));
    }

    #[test]
    fn title_names_voices_scopes_to_after_year_and_uppercase_codes() {
        assert!(!title_names_voices(
            "По соображениям совести (2016) 1080p WEB-DL"
        ));
        assert!(!title_names_voices("Прогулка по воде"));
        assert!(title_names_voices("Увидеть всё (2026) (ПМ) [WEB-DL]"));
        assert!(title_names_voices("Фильм (2026) | ПО | Студия"));
        assert!(!title_names_voices("Фильм (2026) (по) [WEB-DL]"));
        assert!(title_names_voices("Фильм (2026) Многоголосый"));
        assert!(title_names_voices("Movie (2026) Subtitles (Eng)"));
        assert_eq!(after_year("Прогулка по воде"), "Прогулка по воде");
        assert_eq!(after_year("Movie 12026 (2024) Dub"), ") Dub");
        assert_eq!(after_year("Movie (20240) (2024) Dub"), ") Dub");
    }
}

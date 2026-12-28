//! Shared direct-play and HLS audio-choice policy across media servers.

use crate::codecs::{is_decodable_audio_codec, is_hls_supported_video_codec};

#[derive(Debug, Clone)]
pub struct DecoderProfile {
    pub video: Vec<String>,
    pub audio: Vec<String>,
    pub direct: Vec<String>,
    pub no_direct_audio_switch: bool,
}

impl Default for DecoderProfile {
    fn default() -> Self {
        Self {
            video: vec!["h264".into()],
            audio: vec!["aac".into()],
            direct: vec!["mp4".into()],
            no_direct_audio_switch: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioTrackInfo {
    pub codec: String,
    pub lang: Option<String>,
    pub channels: Option<u32>,
    pub default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaPlaybackInfo {
    pub container: String,
    pub video_codec: Option<String>,
    pub audio: Vec<AudioTrackInfo>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DirectPlayOpts {
    pub multi_audio_hls: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlayMode {
    Direct,
    Remux {
        audio_ordinal: Option<i32>,
        copy_audio: bool,
    },
}

pub fn direct_plays(
    info: &MediaPlaybackInfo,
    decoder: Option<&DecoderProfile>,
    ui_lang: Option<&str>,
    opts: DirectPlayOpts,
) -> bool {
    let fallback = DecoderProfile::default();
    let dec = decoder.unwrap_or(&fallback);
    let Some(video_codec) = info.video_codec.as_deref() else {
        return false;
    };
    if info.container == "other"
        || info.container.is_empty()
        || !dec.direct.iter().any(|c| c == &info.container)
        || !dec.video.iter().any(|c| c == video_codec)
    {
        return false;
    }
    if opts.multi_audio_hls && dec.no_direct_audio_switch && info.audio.len() > 1 {
        return false;
    }
    let Some(default_idx) = default_audio_ordinal(info) else {
        return false;
    };
    let target_idx = ui_audio_ordinal(info, ui_lang, dec).unwrap_or(default_idx);
    target_idx == default_idx
        && info
            .audio
            .get(target_idx)
            .is_some_and(|track| dec.audio.iter().any(|c| c == &track.codec))
}

pub fn remux_plays_here(info: &MediaPlaybackInfo, decoder: Option<&DecoderProfile>) -> bool {
    let fallback = DecoderProfile::default();
    let dec = decoder.unwrap_or(&fallback);
    let Some(video_codec) = info.video_codec.as_deref() else {
        return false;
    };
    if info.container == "other" || info.container.is_empty() {
        return false;
    }
    dec.video.iter().any(|c| c == video_codec)
        && is_hls_supported_video_codec(video_codec)
        && (info.audio.is_empty()
            || info
                .audio
                .iter()
                .any(|track| is_decodable_audio_codec(&track.codec)))
}

pub fn remux_audio_choice(info: &MediaPlaybackInfo, ui_lang: Option<&str>) -> Option<(i32, bool)> {
    let want = ui_lang.and_then(normalize_lang);
    let decodable: Vec<(usize, &AudioTrackInfo)> = info
        .audio
        .iter()
        .enumerate()
        .filter(|(_, a)| is_decodable_audio_codec(&a.codec))
        .collect();
    let pick_lang = want.as_deref().and_then(|w| {
        decodable
            .iter()
            .find(|(_, a)| a.default && lang_matches(a.lang.as_deref(), w))
            .or_else(|| {
                decodable
                    .iter()
                    .find(|(_, a)| lang_matches(a.lang.as_deref(), w))
            })
    });
    let &(ord, track) = pick_lang
        .or_else(|| decodable.iter().find(|(_, a)| a.default))
        .or_else(|| decodable.first())?;
    let copy_audio = track.codec.eq_ignore_ascii_case("aac") && track.channels.unwrap_or(2) <= 2;
    Some((ord as i32, copy_audio))
}

pub fn play_mode_for(
    info: &MediaPlaybackInfo,
    decoder: Option<&DecoderProfile>,
    ui_lang: Option<&str>,
    opts: DirectPlayOpts,
) -> Option<PlayMode> {
    if direct_plays(info, decoder, ui_lang, opts) {
        return Some(PlayMode::Direct);
    }
    if remux_plays_here(info, decoder) {
        let choice = remux_audio_choice(info, ui_lang);
        return Some(PlayMode::Remux {
            audio_ordinal: choice.map(|(ord, _)| ord),
            copy_audio: choice.is_some_and(|(_, copy)| copy),
        });
    }
    None
}

pub fn iso_639_1(code: &str) -> Option<&'static str> {
    match code {
        "rus" => Some("ru"),
        "eng" => Some("en"),
        "ukr" => Some("uk"),
        "bel" => Some("be"),
        "deu" | "ger" => Some("de"),
        "fra" | "fre" => Some("fr"),
        "spa" => Some("es"),
        "ita" => Some("it"),
        "por" => Some("pt"),
        "pol" => Some("pl"),
        "jpn" => Some("ja"),
        "kor" => Some("ko"),
        "zho" | "chi" => Some("zh"),
        "tur" => Some("tr"),
        "hin" => Some("hi"),
        "ara" => Some("ar"),
        "nld" | "dut" => Some("nl"),
        "swe" => Some("sv"),
        "nor" => Some("no"),
        "dan" => Some("da"),
        "fin" => Some("fi"),
        "ces" | "cze" => Some("cs"),
        "hun" => Some("hu"),
        "ell" | "gre" => Some("el"),
        "heb" => Some("he"),
        "tha" => Some("th"),
        "ron" | "rum" => Some("ro"),
        "bul" => Some("bg"),
        "srp" => Some("sr"),
        "hrv" => Some("hr"),
        "lit" => Some("lt"),
        "lav" => Some("lv"),
        "est" => Some("et"),
        "kaz" => Some("kk"),
        _ => None,
    }
}

pub fn normalize_lang(code: &str) -> Option<String> {
    let base = code
        .trim()
        .split(['-', '_'])
        .next()?
        .trim()
        .to_ascii_lowercase();
    if base.is_empty() || base == "und" {
        return None;
    }
    Some(iso_639_1(&base).unwrap_or(&base).to_string())
}

pub fn lang_matches(track_lang: Option<&str>, want_lang: &str) -> bool {
    track_lang.and_then(normalize_lang).as_deref() == Some(want_lang)
}

fn default_audio_ordinal(info: &MediaPlaybackInfo) -> Option<usize> {
    (!info.audio.is_empty()).then(|| info.audio.iter().position(|t| t.default).unwrap_or(0))
}

fn ui_audio_ordinal(
    info: &MediaPlaybackInfo,
    ui_lang: Option<&str>,
    dec: &DecoderProfile,
) -> Option<usize> {
    let want = ui_lang.and_then(normalize_lang)?;
    let playable = info.audio.iter().enumerate().filter(|(_, t)| {
        lang_matches(t.lang.as_deref(), &want)
            && (dec.audio.iter().any(|c| c == &t.codec) || is_decodable_audio_codec(&t.codec))
    });
    let mut first = None;
    for (idx, track) in playable {
        if track.default {
            return Some(idx);
        }
        if first.is_none() {
            first = Some(idx);
        }
    }
    first
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mkv_two_audio() -> MediaPlaybackInfo {
        MediaPlaybackInfo {
            container: "mkv".into(),
            video_codec: Some("h264".into()),
            audio: vec![
                AudioTrackInfo {
                    codec: "aac".into(),
                    lang: Some("rus".into()),
                    channels: Some(2),
                    default: true,
                },
                AudioTrackInfo {
                    codec: "aac".into(),
                    lang: Some("eng".into()),
                    channels: Some(2),
                    default: false,
                },
            ],
        }
    }

    #[test]
    fn direct_plays_respects_multi_audio_hls_policy() {
        let info = mkv_two_audio();
        let dec = DecoderProfile {
            video: vec!["h264".into()],
            audio: vec!["aac".into()],
            direct: vec!["mkv".into()],
            no_direct_audio_switch: true,
        };
        assert!(direct_plays(
            &info,
            Some(&dec),
            Some("ru"),
            DirectPlayOpts {
                multi_audio_hls: false
            }
        ));
        assert!(!direct_plays(
            &info,
            Some(&dec),
            Some("ru"),
            DirectPlayOpts {
                multi_audio_hls: true
            }
        ));
        assert!(!direct_plays(
            &info,
            Some(&dec),
            Some("en"),
            DirectPlayOpts {
                multi_audio_hls: false
            }
        ));
        let switchable = DecoderProfile {
            no_direct_audio_switch: false,
            ..dec
        };
        assert!(direct_plays(
            &info,
            Some(&switchable),
            Some("ru"),
            DirectPlayOpts {
                multi_audio_hls: true
            }
        ));
    }
}

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::ffprobe_codecs::{
    detect_bit_depth, inspect_side_data, is_hls_supported_video_codec, map_audio_caps,
    map_video_caps, master_codecs,
};
use crate::types::AudioOrdinal;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct MediaProbeTrack {
    #[serde(rename = "Index")]
    pub(crate) index: usize,
    #[serde(rename = "Type")]
    pub(crate) kind: String,
    #[serde(rename = "CapsName")]
    pub(crate) caps_name: String,
    #[serde(rename = "Title", skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    #[serde(rename = "Language", skip_serializing_if = "Option::is_none")]
    pub(crate) language: Option<String>,
    #[serde(rename = "Channels", skip_serializing_if = "Option::is_none")]
    pub(crate) channels: Option<i64>,
    #[serde(rename = "Width", skip_serializing_if = "Option::is_none")]
    pub(crate) width: Option<i64>,
    #[serde(rename = "Height", skip_serializing_if = "Option::is_none")]
    pub(crate) height: Option<i64>,
    #[serde(rename = "Transfer", skip_serializing_if = "Option::is_none")]
    pub(crate) transfer: Option<String>,
    #[serde(rename = "BitDepth", skip_serializing_if = "Option::is_none")]
    pub(crate) bit_depth: Option<i64>,
    #[serde(rename = "IsDolbyVision", skip_serializing_if = "Option::is_none")]
    pub(crate) is_dolby_vision: Option<bool>,
    #[serde(
        rename = "HasMasteringDisplayInfo",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) has_mastering_display_info: Option<bool>,
    #[serde(
        rename = "HasContentLightLevel",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) has_content_light_level: Option<bool>,
    #[serde(rename = "Codec", default, skip_serializing_if = "Option::is_none")]
    pub(crate) codec: Option<String>,
    #[serde(rename = "Default", default, skip_serializing_if = "Option::is_none")]
    pub(crate) is_default: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct MediaProbeResult {
    #[serde(rename = "Tracks")]
    pub(crate) tracks: Vec<MediaProbeTrack>,
    #[serde(rename = "DurationNS", skip_serializing_if = "Option::is_none")]
    pub(crate) duration_ns: Option<i64>,
    #[serde(
        rename = "StartTimeNS",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) start_time_ns: Option<i64>,
    #[serde(rename = "FileSize", skip_serializing_if = "Option::is_none")]
    pub(crate) file_size: Option<i64>,
}

impl MediaProbeResult {
    pub(crate) fn start_time_sec(&self) -> f64 {
        self.start_time_ns
            .filter(|&ns| ns > 0)
            .map_or(0.0, |ns| (ns as f64) / 1e9)
    }

    pub(crate) fn has_hevc_video(&self) -> bool {
        self.tracks
            .iter()
            .any(|t| t.kind == "video" && t.caps_name == "video/x-h265")
    }

    pub(crate) fn can_copy_aac_audio(&self, audio_ordinal: AudioOrdinal) -> bool {
        let ord = audio_ordinal.as_usize();
        self.tracks.iter().any(|t| {
            t.kind == "audio"
                && t.index == ord
                && t.codec.as_deref() == Some("aac")
                && t.channels.unwrap_or(2) <= 2
        })
    }

    pub(crate) fn unsupported_hls_video_codec(&self) -> Option<&str> {
        let video = self.tracks.iter().find(|t| t.kind == "video")?;
        let caps = video.caps_name.as_str();
        if caps.is_empty() || caps == "video/x-unknown" {
            return None;
        }
        let codec_name = video
            .codec
            .as_deref()
            .unwrap_or_else(|| caps.strip_prefix("video/x-").unwrap_or(caps));
        if is_hls_supported_video_codec(codec_name) {
            return None;
        }
        Some(video.codec.as_deref().unwrap_or(caps))
    }

    pub(crate) fn master_codecs(&self) -> Option<&'static str> {
        let video = self.tracks.iter().find(|t| t.kind == "video")?;
        let codec_name = video
            .codec
            .as_deref()
            .or_else(|| video.caps_name.strip_prefix("video/x-"))?;
        let is_10bit = video.bit_depth.unwrap_or(8) >= 10;
        let has_audio = self.tracks.iter().any(|t| t.kind == "audio");
        master_codecs(codec_name, is_10bit, has_audio)
    }

    pub(crate) fn is_complete_probe(&self) -> bool {
        let Some(video) = self.tracks.iter().find(|t| t.kind == "video") else {
            return false;
        };
        let has_dims = video.width.is_some_and(|w| w > 0) && video.height.is_some_and(|h| h > 0);
        let has_video_codec = !video.caps_name.is_empty() && video.codec.is_some();
        let all_audio_known = self
            .tracks
            .iter()
            .filter(|t| t.kind == "audio")
            .all(|t| !t.caps_name.is_empty() && t.channels.is_some_and(|c| c > 0));
        let has_duration = self.duration_ns.is_some_and(|d| d > 0);
        has_dims && has_video_codec && all_audio_known && has_duration
    }
}

struct TagMeta {
    title: Option<String>,
    language: Option<String>,
}

fn read_tag_meta(obj: &Map<String, Value>) -> TagMeta {
    let tags = obj.get("tags").and_then(Value::as_object);
    let pick = |lo: &str, hi: &str| {
        tags.and_then(|t| t.get(lo).or_else(|| t.get(hi)))
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    TagMeta {
        title: pick("title", "TITLE"),
        language: pick("language", "LANGUAGE"),
    }
}

fn parse_video_track(
    obj: &Map<String, Value>,
    index: usize,
    codec_name: &str,
    meta: TagMeta,
) -> MediaProbeTrack {
    let (dovi, mastering, cll) = inspect_side_data(obj.get("side_data_list"));
    let pix_fmt = obj.get("pix_fmt").and_then(Value::as_str).unwrap_or("");
    let bit_depth = detect_bit_depth(obj.get("bits_per_raw_sample"), pix_fmt);
    MediaProbeTrack {
        index,
        kind: "video".to_string(),
        caps_name: map_video_caps(codec_name),
        title: meta.title,
        language: meta.language,
        channels: None,
        width: obj.get("width").and_then(Value::as_i64).filter(|&w| w > 0),
        height: obj.get("height").and_then(Value::as_i64).filter(|&h| h > 0),
        transfer: obj
            .get("color_transfer")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(str::to_string),
        bit_depth: Some(bit_depth),
        is_dolby_vision: dovi.then_some(true),
        has_mastering_display_info: mastering.then_some(true),
        has_content_light_level: cll.then_some(true),
        codec: (!codec_name.is_empty()).then(|| codec_name.to_ascii_lowercase()),
        is_default: read_disposition_default(obj),
    }
}

fn read_disposition_default(obj: &Map<String, Value>) -> Option<bool> {
    obj.get("disposition")
        .and_then(|d| d.get("default"))
        .and_then(Value::as_i64)
        .map(|v| v != 0)
}

fn parse_audio_track(
    obj: &Map<String, Value>,
    index: usize,
    codec_name: &str,
    meta: TagMeta,
) -> MediaProbeTrack {
    let profile = obj.get("profile").and_then(Value::as_str).unwrap_or("");
    MediaProbeTrack {
        // Use 0-based audio-stream ordinal so `?audio=N` maps directly to `ffmpeg -map 0:a:N`.
        index,
        kind: "audio".to_string(),
        caps_name: map_audio_caps(codec_name, profile),
        title: meta.title,
        language: meta.language,
        channels: obj
            .get("channels")
            .and_then(Value::as_i64)
            .filter(|&c| c > 0),
        codec: (!codec_name.is_empty()).then(|| codec_name.to_ascii_lowercase()),
        is_default: read_disposition_default(obj),
        ..Default::default()
    }
}

fn parse_subtitle_track(
    obj: &Map<String, Value>,
    index: usize,
    codec_name: &str,
    meta: TagMeta,
) -> MediaProbeTrack {
    let clean_codec = codec_name.to_ascii_lowercase();
    let caps_name = if clean_codec.is_empty() {
        "text/x-raw".to_string()
    } else {
        format!("text/x-{clean_codec}")
    };
    MediaProbeTrack {
        index,
        kind: "subtitle".to_string(),
        caps_name,
        title: meta.title,
        language: meta.language,
        is_default: read_disposition_default(obj),
        ..Default::default()
    }
}

pub(crate) fn read_ffprobe_json(raw_text: &str) -> Option<MediaProbeResult> {
    let parsed: Value = serde_json::from_str(raw_text).ok()?;
    let streams = parsed.get("streams")?.as_array()?;
    let mut tracks = Vec::new();
    let (mut video_ord, mut audio_ord, mut sub_ord) = (0usize, 0usize, 0usize);

    for s in streams {
        let Some(obj) = s.as_object() else { continue };
        let attached_pic = obj
            .get("disposition")
            .and_then(|d| d.get("attached_pic"))
            .and_then(Value::as_i64)
            == Some(1);
        if attached_pic {
            continue;
        }
        let kind = obj
            .get("codec_type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let codec_name = obj.get("codec_name").and_then(Value::as_str).unwrap_or("");
        let meta = read_tag_meta(obj);
        match kind.as_str() {
            "video" => {
                tracks.push(parse_video_track(obj, video_ord, codec_name, meta));
                video_ord += 1;
            }
            "audio" => {
                tracks.push(parse_audio_track(obj, audio_ord, codec_name, meta));
                audio_ord += 1;
            }
            "subtitle" => {
                tracks.push(parse_subtitle_track(obj, sub_ord, codec_name, meta));
                sub_ord += 1;
            }
            _ => {}
        }
    }

    let format = parsed.get("format").and_then(Value::as_object);
    let format_duration_sec = format
        .and_then(|f| f.get("duration"))
        .and_then(read_number_like)
        .filter(|&sec| sec > 0.0);
    let duration_sec = format_duration_sec.or_else(|| fallback_stream_duration_sec(streams));
    let duration_ns = duration_sec.map(|sec| (sec * 1e9).round() as i64);
    let start_time_ns = format
        .and_then(|f| f.get("start_time"))
        .and_then(read_number_like)
        .filter(|&sec| sec > 0.0)
        .map(|sec| (sec * 1e9).round() as i64);
    let file_size = format
        .and_then(|f| f.get("size"))
        .and_then(read_number_like)
        .filter(|&sz| sz > 0.0)
        .map(|sz| sz.round() as i64);

    Some(MediaProbeResult {
        tracks,
        duration_ns,
        start_time_ns,
        file_size,
    })
}

pub(super) fn read_number_like(v: &Value) -> Option<f64> {
    if let Some(n) = v.as_f64() {
        return n.is_finite().then_some(n);
    }
    let ok = v.as_str().and_then(|s| s.trim().parse::<f64>().ok())?;
    ok.is_finite().then_some(ok)
}

fn fallback_stream_duration_sec(streams: &[Value]) -> Option<f64> {
    let mut best: Option<f64> = None;
    for s in streams {
        let Some(obj) = s.as_object() else { continue };
        if let Some(sec) = obj
            .get("duration")
            .and_then(read_number_like)
            .filter(|&v| v > 0.0)
        {
            best = Some(best.map_or(sec, |b| b.max(sec)));
        }
        if let Some(tags) = obj.get("tags").and_then(Value::as_object) {
            for (k, v) in tags {
                let upper = k.to_ascii_uppercase();
                if upper == "DURATION" || upper.starts_with("DURATION-") {
                    if let Some(sec) = v.as_str().and_then(parse_hms_duration).filter(|&v| v > 0.0)
                    {
                        best = Some(best.map_or(sec, |b| b.max(sec)));
                    }
                }
            }
        }
    }
    best
}

fn parse_hms_duration(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.contains(':') {
        return trimmed
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v > 0.0);
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    let total = match parts.as_slice() {
        [mm, ss] => mm.parse::<f64>().ok()? * 60.0 + ss.parse::<f64>().ok()?,
        [hh, mm, ss] => {
            hh.parse::<f64>().ok()? * 3600.0
                + mm.parse::<f64>().ok()? * 60.0
                + ss.parse::<f64>().ok()?
        }
        _ => return None,
    };
    (total.is_finite() && total > 0.0).then_some(total)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::super::ffprobe_codecs::{is_headered_container, is_linear_stream_container};
    use super::*;

    #[test]
    fn ffprobe_mapper_matches_torrserver_caps_and_audio_ordinals() {
        let raw = serde_json::json!({
            "format": { "duration": "120.5", "size": "150000000" },
            "streams": [
                {
                    "index": 0,
                    "codec_type": "video",
                    "codec_name": "hevc",
                    "width": 3840,
                    "height": 2160,
                    "pix_fmt": "yuv420p10le",
                    "color_transfer": "smpte2084",
                    "side_data_list": [{ "side_data_type": "DOVI configuration record" }]
                },
                {
                    "index": 1,
                    "codec_type": "audio",
                    "codec_name": "ac3",
                    "channels": 6,
                    "disposition": { "default": 1 },
                    "tags": { "language": "rus", "title": "Dub" }
                },
                {
                    "index": 2,
                    "codec_type": "audio",
                    "codec_name": "eac3",
                    "channels": 6,
                    "disposition": { "default": 0 },
                    "tags": { "language": "eng", "title": "Original" }
                }
            ]
        })
        .to_string();

        let parsed = read_ffprobe_json(&raw).unwrap();
        assert_eq!(parsed.tracks.len(), 3);
        assert_eq!(parsed.tracks[0].caps_name, "video/x-h265");
        assert_eq!(parsed.tracks[0].bit_depth, Some(10));
        assert_eq!(parsed.tracks[0].is_dolby_vision, Some(true));
        assert_eq!(parsed.tracks[0].is_default, None);
        assert_eq!(parsed.tracks[1].index, 0);
        assert_eq!(parsed.tracks[1].caps_name, "audio/x-ac3");
        assert_eq!(parsed.tracks[1].is_default, Some(true));
        assert_eq!(parsed.tracks[2].index, 1);
        assert_eq!(parsed.tracks[2].caps_name, "audio/x-eac3");
        assert_eq!(parsed.tracks[2].is_default, Some(false));
        assert_eq!(parsed.duration_ns, Some(120_500_000_000));
        assert_eq!(parsed.file_size, Some(150_000_000));
    }

    #[test]
    fn falls_back_to_stream_duration_tags_when_format_duration_missing() {
        let raw = serde_json::json!({
            "format": { "size": "150000000" },
            "streams": [
                {
                    "index": 0,
                    "codec_type": "video",
                    "codec_name": "hevc",
                    "width": 1920,
                    "height": 1080,
                    "tags": { "DURATION": "02:01:30.500000000" }
                },
                {
                    "index": 1,
                    "codec_type": "audio",
                    "codec_name": "aac",
                    "channels": 2,
                    "tags": { "DURATION-eng": "01:00:00.000000000" }
                }
            ]
        })
        .to_string();

        let parsed = read_ffprobe_json(&raw).unwrap();
        assert_eq!(parsed.duration_ns, Some(7_290_500_000_000));
    }

    #[test]
    fn probe_helpers_detect_aac_copy_master_codecs_and_linear_containers() {
        let raw = serde_json::json!({
            "format": { "duration": "10.0" },
            "streams": [
                { "index": 0, "codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080 },
                { "index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2 },
                { "index": 2, "codec_type": "audio", "codec_name": "aac", "channels": 6 },
                { "index": 3, "codec_type": "audio", "codec_name": "mp3", "channels": 2 }
            ]
        })
        .to_string();

        let parsed = read_ffprobe_json(&raw).unwrap();
        assert!(parsed.can_copy_aac_audio(AudioOrdinal::new(0)));
        assert!(!parsed.can_copy_aac_audio(AudioOrdinal::new(1)));
        assert!(!parsed.can_copy_aac_audio(AudioOrdinal::new(2)));
        assert!(AudioOrdinal::from_i64(-1).is_none());
        assert_eq!(parsed.master_codecs(), Some("avc1.640028,mp4a.40.2"));

        assert!(is_linear_stream_container("movie.mkv"));
        assert!(is_linear_stream_container("clip.WEBM"));
        assert!(is_linear_stream_container("disc/00001.m2ts"));
        assert!(!is_linear_stream_container("movie.mp4"));
        assert!(!is_linear_stream_container("movie.mov"));

        assert!(is_headered_container("movie.mkv"));
        assert!(is_headered_container("clip.WEBM"));
        assert!(is_headered_container("movie.mp4"));
        assert!(is_headered_container("movie.MOV"));
        assert!(!is_headered_container("disc/00001.m2ts"));
        assert!(!is_headered_container("clip.avi"));
        assert!(parsed.is_complete_probe());

        let missing_dims = read_ffprobe_json(
            &serde_json::json!({
                "streams": [
                    { "index": 0, "codec_type": "video", "codec_name": "h264" },
                    { "index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2 }
                ]
            })
            .to_string(),
        )
        .unwrap();
        assert!(!missing_dims.is_complete_probe());

        let missing_audio_channels = read_ffprobe_json(
            &serde_json::json!({
                "streams": [
                    { "index": 0, "codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080 },
                    { "index": 1, "codec_type": "audio", "codec_name": "ac3", "channels": 0 }
                ]
            })
            .to_string(),
        )
        .unwrap();
        assert!(!missing_audio_channels.is_complete_probe());
    }

    #[test]
    fn ignores_attached_pic_cover_art_and_requires_duration_for_complete_probe() {
        let with_cover_art = read_ffprobe_json(
            &serde_json::json!({
                "format": { "duration": "9948.128", "size": "10550000000" },
                "streams": [
                    {
                        "index": 0,
                        "codec_type": "video",
                        "codec_name": "mjpeg",
                        "width": 0,
                        "height": 0,
                        "disposition": { "attached_pic": 1 }
                    },
                    {
                        "index": 1,
                        "codec_type": "video",
                        "codec_name": "h264",
                        "width": 1920,
                        "height": 1080
                    },
                    {
                        "index": 2,
                        "codec_type": "audio",
                        "codec_name": "eac3",
                        "channels": 6
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();

        assert_eq!(with_cover_art.tracks.len(), 2);
        assert_eq!(with_cover_art.tracks[0].caps_name, "video/x-h264");
        assert_eq!(with_cover_art.tracks[0].index, 0);
        assert_eq!(with_cover_art.tracks[1].caps_name, "audio/x-eac3");
        assert!(with_cover_art.is_complete_probe());

        let missing_duration = read_ffprobe_json(
            &serde_json::json!({
                "format": {},
                "streams": [
                    { "index": 0, "codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080 },
                    { "index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2 }
                ]
            })
            .to_string(),
        )
        .unwrap();
        assert!(!missing_duration.is_complete_probe());

        let mpeg2_remux = read_ffprobe_json(
            &serde_json::json!({
                "format": { "duration": "7175.168", "size": "20227820750" },
                "streams": [
                    { "index": 0, "codec_type": "video", "codec_name": "mpeg2video", "width": 1920, "height": 1080 },
                    { "index": 1, "codec_type": "audio", "codec_name": "dts", "channels": 6 }
                ]
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            mpeg2_remux.unsupported_hls_video_codec(),
            Some("mpeg2video")
        );
    }

    #[test]
    fn master_codecs_and_start_time_handle_10bit_and_av1() {
        let av1_stream = read_ffprobe_json(
            &serde_json::json!({
                "format": { "duration": "10.0" },
                "streams": [
                    { "index": 0, "codec_type": "video", "codec_name": "av1", "width": 1920, "height": 1080 },
                    { "index": 1, "codec_type": "audio", "codec_name": "eac3", "channels": 6 }
                ]
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(av1_stream.unsupported_hls_video_codec(), None);
        assert_eq!(av1_stream.master_codecs(), Some("av01.0.08M.08,mp4a.40.2"));

        let hevc_10_offset = read_ffprobe_json(
            &serde_json::json!({
                "format": { "duration": "120.0", "start_time": "10.500" },
                "streams": [
                    { "index": 0, "codec_type": "video", "codec_name": "hevc", "pix_fmt": "yuv420p10le", "width": 3840, "height": 2160 },
                    { "index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2 }
                ]
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            hevc_10_offset.master_codecs(),
            Some("hvc1.2.4.L153.B0,mp4a.40.2")
        );
        assert!((hevc_10_offset.start_time_sec() - 10.5).abs() < 1e-6);

        let av1_10 = read_ffprobe_json(
            &serde_json::json!({
                "format": { "duration": "60.0" },
                "streams": [
                    { "index": 0, "codec_type": "video", "codec_name": "av1", "bits_per_raw_sample": "10", "width": 1920, "height": 1080 }
                ]
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(av1_10.master_codecs(), Some("av01.0.08M.10"));
    }
}

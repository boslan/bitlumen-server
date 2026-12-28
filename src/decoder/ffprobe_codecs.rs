pub(crate) use platform_media::codecs::{
    is_headered_container, is_hls_supported_video_codec, is_linear_stream_container, master_codecs,
    supports_linear_quick_probe,
};
use serde_json::Value;

use super::ffprobe::read_number_like;

pub(super) fn map_video_caps(codec_name: &str) -> String {
    match codec_name.to_ascii_lowercase().as_str() {
        "h264" | "avc1" => "video/x-h264".to_string(),
        "hevc" | "h265" => "video/x-h265".to_string(),
        "vp9" => "video/x-vp9".to_string(),
        "av1" => "video/x-av1".to_string(),
        "" => "video/x-unknown".to_string(),
        other => format!("video/x-{other}"),
    }
}

pub(super) fn map_audio_caps(codec_name: &str, profile: &str) -> String {
    let c = codec_name.to_ascii_lowercase();
    match c.as_str() {
        "aac" | "mp3" => "audio/mpeg".to_string(),
        "ac3" => "audio/x-ac3".to_string(),
        "eac3" => "audio/x-eac3".to_string(),
        "dca" | "dts" => {
            if profile.to_ascii_lowercase().contains("hd") {
                "audio/x-dts-hd".to_string()
            } else {
                "audio/x-dts".to_string()
            }
        }
        "truehd" => "audio/x-true-hd".to_string(),
        "mlp" => "audio/x-mlp".to_string(),
        "opus" => "audio/x-opus".to_string(),
        "flac" => "audio/x-flac".to_string(),
        _ if c.starts_with("pcm_") => "audio/x-raw".to_string(),
        "" => "audio/x-unknown".to_string(),
        other => format!("audio/x-{other}"),
    }
}

pub(super) fn detect_bit_depth(raw_bits: Option<&Value>, pix_fmt: &str) -> i64 {
    if let Some(bits) = raw_bits.and_then(read_number_like) {
        let b = bits.round() as i64;
        if b >= 8 {
            return b;
        }
    }
    let lower = pix_fmt.to_ascii_lowercase();
    if lower.contains("12le") || lower.contains("12be") || lower.contains("p12") {
        return 12;
    }
    if lower.contains("10le") || lower.contains("10be") || lower.contains("p10") {
        return 10;
    }
    8
}

pub(super) fn inspect_side_data(side_data: Option<&Value>) -> (bool, bool, bool) {
    let Some(items) = side_data.and_then(Value::as_array) else {
        return (false, false, false);
    };
    let (mut dovi, mut mastering, mut cll) = (false, false, false);
    for item in items {
        let kind = item
            .get("side_data_type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        dovi |= kind.contains("dovi") || kind.contains("dolby vision");
        mastering |= kind.contains("mastering display");
        cll |= kind.contains("content light level");
    }
    (dovi, mastering, cll)
}

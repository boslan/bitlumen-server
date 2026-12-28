pub fn is_linear_stream_container(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [".mkv", ".webm", ".avi", ".ts", ".m2ts"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

pub fn is_headered_container(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [".mkv", ".webm", ".mp4", ".mov"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/// Only Matroska and WebM guarantee stream headers at byte 0; MP4 and MOV may place `moov` at EOF,
/// where `-seekable 0` forces `ffprobe` to scan linearly across multi-gigabyte `mdat` payloads.
pub fn supports_linear_quick_probe(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [".mkv", ".webm"].iter().any(|ext| lower.ends_with(ext))
}

pub fn normalize_video_codec(codec: &str) -> &str {
    match codec.trim() {
        c if c.eq_ignore_ascii_case("h264")
            || c.eq_ignore_ascii_case("avc")
            || c.eq_ignore_ascii_case("avc1") =>
        {
            "h264"
        }
        c if c.eq_ignore_ascii_case("hevc")
            || c.eq_ignore_ascii_case("h265")
            || c.eq_ignore_ascii_case("hvc1")
            || c.eq_ignore_ascii_case("hev1") =>
        {
            "hevc"
        }
        c if c.eq_ignore_ascii_case("vp9") || c.eq_ignore_ascii_case("vp09") => "vp9",
        c if c.eq_ignore_ascii_case("av1") || c.eq_ignore_ascii_case("av01") => "av1",
        other => other,
    }
}

pub fn is_hevc_video_codec(codec: &str) -> bool {
    normalize_video_codec(codec) == "hevc"
}

pub fn is_hls_supported_video_codec(codec: &str) -> bool {
    matches!(
        normalize_video_codec(codec),
        "h264" | "hevc" | "vp9" | "av1"
    )
}

/// Audio codecs decodable by the bundled minimal FFmpeg (`scripts/ffmpeg-minimal.sh`).
pub fn is_decodable_audio_codec(codec: &str) -> bool {
    let lower = codec.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "aac"
            | "aac_latm"
            | "ac3"
            | "eac3"
            | "dca"
            | "dts"
            | "truehd"
            | "mlp"
            | "flac"
            | "opus"
            | "vorbis"
            | "mp2"
            | "mp3"
            | "mp3float"
            | "alac"
    ) || lower.starts_with("pcm_")
}

#[allow(clippy::fn_params_excessive_bools)]
pub fn master_codecs(video_codec: &str, is_10bit: bool, has_audio: bool) -> Option<&'static str> {
    let norm = normalize_video_codec(video_codec);
    match (norm, is_10bit, has_audio) {
        ("h264", true, true) => Some("avc1.6e0028,mp4a.40.2"),
        ("h264", true, false) => Some("avc1.6e0028"),
        ("h264", false, true) => Some("avc1.640028,mp4a.40.2"),
        ("h264", false, false) => Some("avc1.640028"),
        ("hevc", true, true) => Some("hvc1.2.4.L153.B0,mp4a.40.2"),
        ("hevc", true, false) => Some("hvc1.2.4.L153.B0"),
        ("hevc", false, true) => Some("hvc1.1.6.L120.90,mp4a.40.2"),
        ("hevc", false, false) => Some("hvc1.1.6.L120.90"),
        ("vp9", true, true) => Some("vp09.02.10.10,mp4a.40.2"),
        ("vp9", true, false) => Some("vp09.02.10.10"),
        ("vp9", false, true) => Some("vp09.00.10.08,mp4a.40.2"),
        ("vp9", false, false) => Some("vp09.00.10.08"),
        ("av1", true, true) => Some("av01.0.08M.10,mp4a.40.2"),
        ("av1", true, false) => Some("av01.0.08M.10"),
        ("av1", false, true) => Some("av01.0.08M.08,mp4a.40.2"),
        ("av1", false, false) => Some("av01.0.08M.08"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_and_container_helpers_match_expected_sets() {
        assert!(is_hls_supported_video_codec("h264"));
        assert!(is_hls_supported_video_codec("H265"));
        assert!(is_hls_supported_video_codec("vp9"));
        assert!(is_hls_supported_video_codec("av1"));
        assert!(!is_hls_supported_video_codec("mpeg4"));

        assert!(is_decodable_audio_codec("aac"));
        assert!(is_decodable_audio_codec("dts"));
        assert!(is_decodable_audio_codec("dca"));
        assert!(is_decodable_audio_codec("truehd"));
        assert!(is_decodable_audio_codec("eac3"));
        assert!(is_decodable_audio_codec("pcm_s24le"));
        assert!(!is_decodable_audio_codec("wmav2"));

        assert_eq!(
            master_codecs("h264", false, true),
            Some("avc1.640028,mp4a.40.2")
        );
        assert_eq!(
            master_codecs("hevc", true, true),
            Some("hvc1.2.4.L153.B0,mp4a.40.2")
        );

        assert!(is_headered_container("episode.mp4"));
        assert!(supports_linear_quick_probe("episode.mkv"));
        assert!(supports_linear_quick_probe("episode.webm"));
        assert!(!supports_linear_quick_probe("episode.mp4"));
        assert!(!supports_linear_quick_probe("episode.mov"));
        assert_eq!(master_codecs("av1", true, false), Some("av01.0.08M.10"));
    }
}

use std::fmt::Write as _;

pub const DEFAULT_BANDWIDTH: u64 = 8_000_000;

#[derive(Clone, Copy)]
pub struct MasterStreamAttrs<'a> {
    pub bandwidth: u64,
    pub resolution: Option<(i64, i64)>,
    pub video_range: Option<&'a str>,
    pub codecs: Option<&'a str>,
    pub frame_rate: Option<f64>,
}

impl Default for MasterStreamAttrs<'_> {
    fn default() -> Self {
        Self {
            bandwidth: DEFAULT_BANDWIDTH,
            resolution: None,
            video_range: None,
            codecs: None,
            frame_rate: None,
        }
    }
}

pub fn estimate_bandwidth(size_bytes: Option<u64>, duration_sec: Option<f64>) -> u64 {
    let (Some(size), Some(dur_sec)) = (
        size_bytes.filter(|&s| s > 0),
        duration_sec.filter(|&d| d.is_finite() && d > 0.0),
    ) else {
        return DEFAULT_BANDWIDTH;
    };
    let bps = ((size as f64) * 8.0 / dur_sec) * 1.15;
    if !bps.is_finite() || bps <= 0.0 {
        return DEFAULT_BANDWIDTH;
    }
    (bps.round() as u64).clamp(500_000, 120_000_000)
}

#[derive(Clone, Copy)]
pub struct MasterAudioRendition<'a> {
    pub name: &'a str,
    pub lang: Option<&'a str>,
    pub uri: &'a str,
    pub default: bool,
}

fn escape_attr_value(raw: &str) -> String {
    raw.replace(['"', '\r', '\n'], " ")
}

pub fn build_demuxed_master_playlist(
    video_uri: &str,
    attrs: MasterStreamAttrs<'_>,
    audio: &[MasterAudioRendition<'_>],
) -> String {
    let mut out = String::from("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-INDEPENDENT-SEGMENTS\n");
    for track in audio {
        let name = escape_attr_value(track.name);
        let flag = if track.default { "YES" } else { "NO" };
        let _ = write!(
            out,
            "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"{name}\""
        );
        if let Some(lang) = track.lang.filter(|s| !s.is_empty()) {
            let clean_lang = escape_attr_value(lang);
            let _ = write!(out, ",LANGUAGE=\"{clean_lang}\"");
        }
        let _ = writeln!(
            out,
            ",DEFAULT={flag},AUTOSELECT={flag},URI=\"{}\"",
            track.uri
        );
    }
    let mut inf = format!("#EXT-X-STREAM-INF:BANDWIDTH={}", attrs.bandwidth.max(1));
    if let Some((w, h)) = attrs.resolution.filter(|&(w, h)| w > 0 && h > 0) {
        let _ = write!(inf, ",RESOLUTION={w}x{h}");
    }
    if let Some(fps) = attrs.frame_rate.filter(|&f| f.is_finite() && f > 0.0) {
        let _ = write!(inf, ",FRAME-RATE={fps:.3}");
    }
    if let Some(vr) = attrs.video_range.filter(|s| !s.is_empty()) {
        let _ = write!(inf, ",VIDEO-RANGE={vr}");
    }
    if let Some(c) = attrs.codecs.filter(|s| !s.is_empty()) {
        let _ = write!(inf, ",CODECS=\"{c}\"");
    }
    if !audio.is_empty() {
        inf.push_str(",AUDIO=\"aud\"");
    }
    let _ = writeln!(out, "{inf}\n{video_uri}");
    out
}

pub fn build_master_playlist(stream_uri: &str, attrs: MasterStreamAttrs<'_>) -> String {
    build_demuxed_master_playlist(stream_uri, attrs, &[])
}

pub fn parse_segment_number(resource: &str) -> Option<i64> {
    let inner = resource.strip_prefix("seg-")?.strip_suffix(".m4s")?;
    if inner.is_empty() || !inner.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    inner.parse::<i64>().ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn master_playlist_renders_stream_attrs_when_known_and_falls_back_cleanly() {
        let rich = build_master_playlist(
            "stream.m3u8?index=1&audio=0&sid=tv1",
            MasterStreamAttrs {
                bandwidth: 14_500_000,
                resolution: Some((3840, 2160)),
                video_range: Some("PQ"),
                codecs: Some("hvc1.1.6.L120.90,mp4a.40.2"),
                frame_rate: None,
            },
        );
        assert!(rich.contains("BANDWIDTH=14500000"));
        assert!(rich.contains("RESOLUTION=3840x2160"));
        assert!(rich.contains("VIDEO-RANGE=PQ"));
        assert!(rich.contains("CODECS=\"hvc1.1.6.L120.90,mp4a.40.2\""));
        assert!(rich.contains("stream.m3u8?index=1&audio=0&sid=tv1"));

        let plain =
            build_master_playlist("stream.m3u8?index=1&audio=0", MasterStreamAttrs::default());
        assert!(plain.contains("BANDWIDTH=8000000"));
        assert!(!plain.contains("RESOLUTION="));
        assert!(!plain.contains("VIDEO-RANGE="));
        assert!(!plain.contains("CODECS="));

        assert_eq!(parse_segment_number("seg-00042.m4s"), Some(42));
        assert_eq!(parse_segment_number("seg-.m4s"), None);
    }

    #[test]
    fn demuxed_master_handles_zero_one_and_two_audio_tracks() {
        let none =
            build_demuxed_master_playlist("video/stream.m3u8", MasterStreamAttrs::default(), &[]);
        assert!(!none.contains("#EXT-X-MEDIA"));
        assert!(!none.contains("AUDIO=\"aud\""));

        let one = build_demuxed_master_playlist(
            "video/stream.m3u8",
            MasterStreamAttrs::default(),
            &[MasterAudioRendition {
                name: "Dub \"RHS\"",
                lang: Some("ru"),
                uri: "audio-0/stream.m3u8",
                default: true,
            }],
        );
        assert!(one.contains("AUDIO=\"aud\""));
        assert!(one.contains("NAME=\"Dub  RHS \""));
        assert!(one.contains("LANGUAGE=\"ru\""));
        assert!(one.contains("DEFAULT=YES,AUTOSELECT=YES,URI=\"audio-0/stream.m3u8\""));

        let two = build_demuxed_master_playlist(
            "video/stream.m3u8",
            MasterStreamAttrs::default(),
            &[
                MasterAudioRendition {
                    name: "RU",
                    lang: Some("ru"),
                    uri: "audio-0/stream.m3u8",
                    default: true,
                },
                MasterAudioRendition {
                    name: "Original",
                    lang: None,
                    uri: "audio-1/stream.m3u8",
                    default: false,
                },
            ],
        );
        assert!(two.contains("DEFAULT=NO,AUTOSELECT=NO,URI=\"audio-1/stream.m3u8\""));
        assert!(!two.contains("NAME=\"Original\",LANGUAGE="));
    }
}

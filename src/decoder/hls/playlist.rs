use axum::body::Body;
use axum::http::header::{CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{Method, Response, StatusCode};
use bytes::Bytes;
use platform_media::hls::{estimate_bandwidth, MasterStreamAttrs};

use crate::decoder::ffprobe::MediaProbeResult;
use crate::http_torrents::HttpError;

pub(super) fn master_attrs_from_probe(probe: &MediaProbeResult) -> MasterStreamAttrs<'static> {
    let size = probe.file_size.filter(|&s| s > 0).map(|s| s as u64);
    let dur = probe
        .duration_ns
        .filter(|&d| d > 0)
        .map(|d| (d as f64) / 1e9);
    MasterStreamAttrs {
        bandwidth: estimate_bandwidth(size, dur),
        resolution: probe_video_resolution(probe),
        video_range: Some(probe_video_range(probe)),
        codecs: probe.master_codecs(),
        frame_rate: None,
    }
}

fn probe_video_resolution(probe: &MediaProbeResult) -> Option<(i64, i64)> {
    let video = probe.tracks.iter().find(|t| t.kind == "video")?;
    match (video.width, video.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some((w, h)),
        _ => None,
    }
}

fn probe_video_range(probe: &MediaProbeResult) -> &'static str {
    let Some(video) = probe.tracks.iter().find(|t| t.kind == "video") else {
        return "SDR";
    };
    if video.is_dolby_vision == Some(true)
        || video.transfer.as_deref() == Some("smpte2084")
        || video.has_mastering_display_info == Some(true)
        || video.has_content_light_level == Some(true)
    {
        "PQ"
    } else if video.transfer.as_deref() == Some("arib-std-b67") {
        "HLG"
    } else {
        "SDR"
    }
}

pub(super) fn text_response(
    method: &Method,
    text: String,
    content_type: &'static str,
    cache_control: &'static str,
) -> Result<Response<Body>, HttpError> {
    let len = text.len();
    let builder = Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, content_type)
        .header(CONTENT_LENGTH, len.to_string())
        .header(CACHE_CONTROL, cache_control);
    let body = if *method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(text)
    };
    builder
        .body(body)
        .map_err(|e| HttpError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

pub(super) fn serve_bytes(
    method: &Method,
    bytes: Bytes,
    content_type: &'static str,
) -> Result<Response<Body>, HttpError> {
    let size = bytes.len();
    let body = if *method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(bytes)
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, content_type)
        .header(CONTENT_LENGTH, size.to_string())
        .header(CACHE_CONTROL, "public, max-age=300")
        .body(body)
        .map_err(|e| HttpError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use platform_media::hls::build_master_playlist;

    #[test]
    fn master_playlist_renders_stream_attrs_from_probe() {
        let hdr_probe = crate::decoder::ffprobe::read_ffprobe_json(
            &serde_json::json!({
                "format": { "duration": "100.0", "size": "100000000" },
                "streams": [
                    {
                        "index": 0,
                        "codec_type": "video",
                        "codec_name": "hevc",
                        "width": 3840,
                        "height": 2160,
                        "color_transfer": "smpte2084"
                    },
                    { "index": 1, "codec_type": "audio", "codec_name": "eac3", "channels": 6 }
                ]
            })
            .to_string(),
        )
        .unwrap();
        let hdr_attrs = master_attrs_from_probe(&hdr_probe);
        assert_eq!(hdr_attrs.bandwidth, 9_200_000);
        assert_eq!(hdr_attrs.resolution, Some((3840, 2160)));
        assert_eq!(hdr_attrs.video_range, Some("PQ"));
        assert_eq!(hdr_attrs.codecs, Some("hvc1.1.6.L120.90,mp4a.40.2"));
        let text = build_master_playlist("stream.m3u8?index=1&audio=0", hdr_attrs);
        assert!(text.contains("VIDEO-RANGE=PQ"));
    }
}
